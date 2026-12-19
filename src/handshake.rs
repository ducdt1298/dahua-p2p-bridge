//! Relay-mode connection setup through Easy4IP, then the PTCP Sync exchange.
//!
//! Sequence (mirrors the official client, as captured by dh-p2p):
//! ```text
//! A→main   /probe/p2psrv, /online/p2psrv/{SN} → US p2p server, /online/relay → relay
//! B→p2psrv /probe/device/{SN}
//! A→main   DHPOST /device/{SN}/p2p-channel          (answer read later)
//! B→relay  /relay/agent → Token, Agent
//! B→agent  DHPOST /relay/start/{Token}
//! A←main   100 Trying, 200 "Server Nat Info!"        (403 = device wants auth)
//! B→main   DHPOST /device/{SN}/relay-channel <agentAddr>
//! B←agent  200 "Server Nat Info!"                    (device has joined the agent)
//! B↔agent  PTCP Sync / Sync                           → session ready on socket B
//! ```

use crate::cloud::{parse_addr, resolve, Signal, EASY4IP_KEY, EASY4IP_USER};
use crate::ptcp::{self, Header};
use anyhow::{bail, Context, Result};
use std::net::SocketAddr;
use std::sync::atomic::AtomicU32;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::{timeout_at, Instant};
use tracing::{debug, info};

const STEP: Duration = Duration::from_secs(5);

pub struct Established {
    pub sock: UdpSocket,
    pub peer: SocketAddr,
    /// Device's `lmid` from its Sync, to echo as `rmid`.
    pub peer_lmid: u32,
}

pub async fn relay(cloud: &str, serial: &str) -> Result<Established> {
    let main = resolve(cloud).await?;
    let cseq = Arc::new(AtomicU32::new(0));
    let mut a = Signal::bind(EASY4IP_USER, EASY4IP_KEY, cseq.clone()).await?;
    let mut b = Signal::bind(EASY4IP_USER, EASY4IP_KEY, cseq).await?;

    a.call(main, "/probe/p2psrv", None, STEP).await?;
    let res = a
        .call(main, &format!("/online/p2psrv/{serial}"), None, STEP)
        .await
        .context("device not registered/online on this cloud")?;
    let p2psrv = parse_addr(&res.need_tag("US")?)?;
    let relay = parse_addr(
        &a.call(main, "/online/relay", None, STEP)
            .await?
            .need_tag("Address")?,
    )?;
    debug!(%p2psrv, %relay, "servers");

    b.call(p2psrv, &format!("/probe/device/{serial}"), None, STEP)
        .await
        .context("device offline")?;

    let cid: [u8; 8] = rand::random();
    let identify = cid
        .iter()
        .map(|x| format!("{x:x}"))
        .collect::<Vec<_>>()
        .join(" ");
    let p2p_body = format!(
        "<body><Identify>{identify}</Identify><IpEncrpt>true</IpEncrpt>\
         <LocalAddr>127.0.0.1:{}</LocalAddr><version>5.0.0</version></body>",
        a.local_port()
    );
    a.send(
        main,
        &format!("/device/{serial}/p2p-channel"),
        Some(&p2p_body),
    )
    .await?;

    let res = b.call(relay, "/relay/agent", None, STEP).await?;
    let token = res.need_tag("Token")?;
    let agent = parse_addr(&res.need_tag("Agent")?)?;
    b.call(
        agent,
        &format!("/relay/start/{token}"),
        Some("<body><Client>:0</Client></body>"),
        STEP,
    )
    .await?;

    let res = a
        .read(main, Duration::from_secs(10), true)
        .await
        .context("p2p-channel")?;
    if res.code == 403 {
        bail!("device requires P2P authentication (403); not implemented yet");
    }
    if res.code >= 300 {
        bail!("p2p-channel: {} {}", res.code, res.status);
    }
    debug!(
        pub_addr = ?res.tag("PubAddr"),
        policy = ?res.tag("Policy"),
        version = ?res.tag("version"),
        "device NAT info"
    );

    b.send(
        main,
        &format!("/device/{serial}/relay-channel"),
        Some(&format!("<body><agentAddr>{agent}</agentAddr></body>")),
    )
    .await?;
    let res = b
        .read_any(&[agent, main], Duration::from_secs(10), true)
        .await
        .context("relay-channel")?;
    if res.code >= 300 {
        bail!("relay-channel: {} {}", res.code, res.status);
    }

    // PTCP Sync on socket B, towards the agent.
    let sock = b.into_socket();
    let sync = ptcp::encode(
        &Header {
            seq: 0,
            ack: 0,
            pid: ptcp::PID_SYNC,
            lmid: 0,
            rmid: 0,
        },
        &ptcp::SYNC_BODY,
    );
    let mut buf = vec![0u8; 4096];
    for attempt in 1..=5 {
        sock.send_to(&sync, agent).await?;
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let (n, src) = match timeout_at(deadline, sock.recv_from(&mut buf)).await {
                Ok(r) => r?,
                Err(_) => break,
            };
            debug!(%src, n, head = %String::from_utf8_lossy(&buf[..n.min(48)]), "datagram during sync");
            if src != agent {
                continue;
            }
            if let Some((h, body)) = ptcp::decode(&buf[..n]) {
                if matches!(ptcp::parse_body(body), ptcp::Body::Sync) {
                    info!(%agent, "PTCP session established via relay");
                    return Ok(Established {
                        sock,
                        peer: agent,
                        peer_lmid: h.lmid,
                    });
                }
            }
        }
        debug!(attempt, "no Sync answer yet");
    }
    bail!("no PTCP Sync answer from agent {agent}")
}
