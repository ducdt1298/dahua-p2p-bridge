//! One PTCP session (actor): reliable, ordered byte delivery over the relay plus
//! multiplexing of many tunneled TCP connections ("realms").
//!
//! What dh-p2p's PoC lacked and this adds (in testing, a single lost
//! datagram killed the stream there, because it acknowledged past the hole):
//! * cumulative ACK of contiguous data only, out-of-order buffer;
//! * retransmission of our own segments (RTO with backoff + fast retransmit);
//! * liveness detection so the supervisor can rebuild the session.

use crate::handshake::Established;
use crate::ptcp::{self, seq_le, seq_lt, Body, Header};
use anyhow::{bail, Result};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{interval, sleep_until, Instant, MissedTickBehavior};
use tracing::{debug, info, trace, warn};

const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
// The device delays ACKs of heartbeats by ~1s; avoid spurious retransmits.
const RTO_BASE: Duration = Duration::from_millis(1500);
const RTO_MAX: Duration = Duration::from_secs(8);
const MAX_RETRIES: u32 = 10;
const SEND_WINDOW: usize = 64 * 1024;
const MAX_CHUNK: usize = 1200;
const OOO_LIMIT: usize = 8 * 1024 * 1024;
/// Advertised receive window (we consume immediately).
const PID_WINDOW: u32 = 0x0000_FFFF;

pub enum Cmd {
    /// Open a tunneled TCP connection to `port` on the device.
    Open {
        realm: u32,
        port: u16,
        to_client: mpsc::Sender<Vec<u8>>,
        opened: oneshot::Sender<()>,
    },
    Data {
        realm: u32,
        data: Vec<u8>,
    },
    Close {
        realm: u32,
    },
}

struct Realm {
    to_client: mpsc::Sender<Vec<u8>>,
    opened: Option<oneshot::Sender<()>>,
}

struct Seg {
    seq: u32,
    body: Vec<u8>,
    sent_at: Option<Instant>,
    tries: u32,
}

#[derive(Default, Debug)]
struct Stats {
    rx_pkts: u64,
    rx_bytes: u64,
    tx_pkts: u64,
    rexmit: u64,
    ooo: u64,
    dup: u64,
    dropped_ooo: u64,
}

pub struct Session {
    sock: tokio::net::UdpSocket,
    peer: std::net::SocketAddr,
    snd_nxt: u32,
    snd_una: u32,
    queue: VecDeque<Seg>,
    rcv_nxt: u32,
    ooo: BTreeMap<u32, Vec<u8>>,
    ooo_bytes: usize,
    lmid: u32,
    rmid: u32,
    rto: Duration,
    dup_acks: u32,
    last_rx: Instant,
    realms: HashMap<u32, Realm>,
    stats: Stats,
    dead_after: Duration,
}

impl Session {
    pub fn new(est: Established, dead_after: Duration) -> Self {
        Self {
            sock: est.sock,
            peer: est.peer,
            // Both Syncs (4 bytes) are already exchanged.
            snd_nxt: 4,
            snd_una: 4,
            queue: VecDeque::new(),
            rcv_nxt: 4,
            ooo: BTreeMap::new(),
            ooo_bytes: 0,
            lmid: 1,
            rmid: est.peer_lmid,
            rto: RTO_BASE,
            dup_acks: 0,
            last_rx: Instant::now(),
            realms: HashMap::new(),
            stats: Stats::default(),
            dead_after,
        }
    }

    pub async fn run(mut self, cmds: &mut mpsc::Receiver<Cmd>) -> Result<()> {
        let mut hb = interval(HEARTBEAT_EVERY);
        hb.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut report = interval(Duration::from_secs(60));
        report.tick().await;
        let mut buf = vec![0u8; 65536];

        let result = loop {
            tokio::select! {
                r = self.sock.recv_from(&mut buf) => {
                    let (n, src) = r?;
                    let mut need_ack = self.on_datagram(&buf[..n], src).await;
                    // Coalesce ACKs for whatever else is already queued.
                    for _ in 0..64 {
                        match self.sock.try_recv_from(&mut buf) {
                            Ok((n, src)) => need_ack |= self.on_datagram(&buf[..n], src).await,
                            Err(_) => break,
                        }
                    }
                    if need_ack {
                        self.send_ack().await?;
                    }
                    self.pump().await?;
                }
                cmd = cmds.recv() => {
                    match cmd {
                        Some(cmd) => self.on_cmd(cmd),
                        None => break Ok(()),
                    }
                    self.pump().await?;
                }
                // Wake only when something is due (no fixed polling tick).
                _ = sleep_until(self.next_deadline()) => {
                    if let Err(e) = self.on_tick().await { break Err(e); }
                }
                _ = hb.tick() => {
                    self.enqueue(ptcp::heartbeat());
                    self.pump().await?;
                }
                _ = report.tick() => {
                    info!(stats = ?self.stats, realms = self.realms.len(), inflight = self.inflight(), "session stats");
                }
            }
        };
        info!(stats = ?self.stats, "session ended");
        result
    }

    fn next_lmid(&mut self) -> u32 {
        let id = self.lmid;
        self.lmid = self.lmid.wrapping_add(1);
        id
    }

    async fn send_raw(&mut self, seq: u32, body: &[u8]) -> Result<()> {
        let h = Header {
            seq,
            ack: self.rcv_nxt,
            pid: PID_WINDOW,
            lmid: self.next_lmid(),
            rmid: self.rmid,
        };
        trace!(?h, len = body.len(), ">>>");
        self.sock
            .send_to(&ptcp::encode(&h, body), self.peer)
            .await?;
        self.stats.tx_pkts += 1;
        Ok(())
    }

    async fn send_ack(&mut self) -> Result<()> {
        self.send_raw(self.snd_nxt, &[]).await
    }

    fn enqueue(&mut self, body: Vec<u8>) {
        let seq = self.snd_nxt;
        self.snd_nxt = self.snd_nxt.wrapping_add(body.len() as u32);
        self.queue.push_back(Seg {
            seq,
            body,
            sent_at: None,
            tries: 0,
        });
    }

    fn inflight(&self) -> usize {
        self.queue
            .iter()
            .filter(|s| s.sent_at.is_some())
            .map(|s| s.body.len())
            .sum()
    }

    /// Send queued segments that fit in the window.
    async fn pump(&mut self) -> Result<()> {
        let mut inflight = self.inflight();
        let now = Instant::now();
        let mut to_send = Vec::new();
        for seg in self.queue.iter_mut() {
            if seg.sent_at.is_some() {
                continue;
            }
            if inflight + seg.body.len() > SEND_WINDOW && inflight > 0 {
                break;
            }
            inflight += seg.body.len();
            seg.sent_at = Some(now);
            seg.tries = 1;
            to_send.push((seg.seq, seg.body.clone()));
        }
        for (seq, body) in to_send {
            self.send_raw(seq, &body).await?;
        }
        Ok(())
    }

    async fn retransmit_head(&mut self) -> Result<()> {
        let Some(seg) = self.queue.front_mut() else {
            return Ok(());
        };
        if seg.sent_at.is_none() {
            return Ok(());
        }
        seg.tries += 1;
        seg.sent_at = Some(Instant::now());
        let (seq, body, tries) = (seg.seq, seg.body.clone(), seg.tries);
        if tries > MAX_RETRIES {
            bail!("segment seq={seq} not acknowledged after {MAX_RETRIES} retries");
        }
        debug!(seq, tries, rto = ?self.rto, "retransmit");
        self.stats.rexmit += 1;
        self.send_raw(seq, &body).await
    }

    /// Earliest of: liveness timeout, retransmission timeout of the oldest
    /// unacknowledged segment.
    fn next_deadline(&self) -> Instant {
        let dead = self.last_rx + self.dead_after;
        match self.queue.front().and_then(|s| s.sent_at) {
            Some(t) => dead.min(t + self.rto),
            None => dead,
        }
    }

    async fn on_tick(&mut self) -> Result<()> {
        if self.last_rx.elapsed() >= self.dead_after {
            bail!("peer silent for {:?}", self.last_rx.elapsed());
        }
        let due = self
            .queue
            .front()
            .and_then(|s| s.sent_at)
            .map(|t| t.elapsed() >= self.rto)
            .unwrap_or(false);
        if due {
            self.rto = (self.rto * 2).min(RTO_MAX);
            self.retransmit_head().await?;
        }
        Ok(())
    }

    /// Returns true if an ACK should be sent.
    async fn on_datagram(&mut self, buf: &[u8], src: std::net::SocketAddr) -> bool {
        if src != self.peer {
            debug!(%src, "ignoring datagram from unexpected source");
            return false;
        }
        let Some((h, body)) = ptcp::decode(buf) else {
            debug!(len = buf.len(), "ignoring non-PTCP datagram");
            return false;
        };
        trace!(?h, len = body.len(), "<<<");
        self.last_rx = Instant::now();
        self.stats.rx_pkts += 1;
        self.rmid = h.lmid;
        self.on_ack(h.ack).await;

        if body.is_empty() {
            return false;
        }
        let len = body.len() as u32;
        if h.seq == self.rcv_nxt {
            self.rcv_nxt = self.rcv_nxt.wrapping_add(len);
            self.deliver(body);
            // Drain contiguous out-of-order segments.
            while let Some(b) = self.ooo.remove(&self.rcv_nxt) {
                self.ooo_bytes -= b.len();
                self.rcv_nxt = self.rcv_nxt.wrapping_add(b.len() as u32);
                self.deliver(&b);
            }
        } else if seq_lt(self.rcv_nxt, h.seq) {
            self.stats.ooo += 1;
            if self.ooo_bytes + body.len() <= OOO_LIMIT {
                if !self.ooo.contains_key(&h.seq) {
                    self.ooo_bytes += body.len();
                    self.ooo.insert(h.seq, body.to_vec());
                }
            } else {
                self.stats.dropped_ooo += 1;
            }
            debug!(seq = h.seq, expected = self.rcv_nxt, "out of order");
        } else {
            self.stats.dup += 1;
            trace!(seq = h.seq, "duplicate");
        }
        true
    }

    async fn on_ack(&mut self, ack: u32) {
        if seq_lt(self.snd_una, ack) && seq_le(ack, self.snd_nxt) {
            self.snd_una = ack;
            while let Some(seg) = self.queue.front() {
                let end = seg.seq.wrapping_add(seg.body.len() as u32);
                if seg.sent_at.is_some() && seq_le(end, ack) {
                    self.queue.pop_front();
                } else {
                    break;
                }
            }
            self.rto = RTO_BASE;
            self.dup_acks = 0;
        } else if ack == self.snd_una && self.queue.front().is_some_and(|s| s.sent_at.is_some()) {
            self.dup_acks += 1;
            if self.dup_acks == 3 {
                let _ = self.retransmit_head().await;
            }
        }
    }

    fn deliver(&mut self, body: &[u8]) {
        self.stats.rx_bytes += body.len() as u64;
        match ptcp::parse_body(body) {
            Body::Payload { realm, data } => {
                let Some(r) = self.realms.get(&realm) else {
                    trace!(
                        realm = format_args!("{realm:08x}"),
                        "data for unknown realm"
                    );
                    return;
                };
                if r.to_client.try_send(data.to_vec()).is_err() {
                    warn!(
                        realm = format_args!("{realm:08x}"),
                        "client too slow or gone, closing"
                    );
                    self.realms.remove(&realm);
                    self.enqueue(ptcp::status(realm, b"DISC"));
                }
            }
            Body::Status { realm, status } => {
                let s = String::from_utf8_lossy(status);
                debug!(realm = format_args!("{realm:08x}"), status = %s, "status");
                match status {
                    b"CONN" => {
                        if let Some(tx) = self.realms.get_mut(&realm).and_then(|r| r.opened.take())
                        {
                            let _ = tx.send(());
                        }
                    }
                    b"DISC" if self.realms.remove(&realm).is_some() => {
                        // Device closed it: confirm.
                        self.enqueue(ptcp::status(realm, b"DISC"));
                    }
                    _ => {}
                }
            }
            Body::Heartbeat => trace!("peer heartbeat"),
            Body::Sync => debug!("peer re-sync"),
            Body::Bind { realm, port } => debug!(realm, port, "unexpected bind from peer"),
            Body::Other(b) => debug!(first = b[0], len = b.len(), "unhandled body"),
            Body::Empty => {}
        }
    }

    fn on_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Open {
                realm,
                port,
                to_client,
                opened,
            } => {
                debug!(realm = format_args!("{realm:08x}"), port, "open");
                self.realms.insert(
                    realm,
                    Realm {
                        to_client,
                        opened: Some(opened),
                    },
                );
                self.enqueue(ptcp::bind(realm, port));
            }
            Cmd::Data { realm, data } => {
                if !self.realms.contains_key(&realm) {
                    return;
                }
                for chunk in data.chunks(MAX_CHUNK) {
                    self.enqueue(ptcp::payload(realm, chunk));
                }
            }
            Cmd::Close { realm } => {
                if self.realms.remove(&realm).is_some() {
                    debug!(realm = format_args!("{realm:08x}"), "close");
                    self.enqueue(ptcp::status(realm, b"DISC"));
                }
            }
        }
    }
}
