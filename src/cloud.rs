//! Easy4IP signalling: HTTP-like text requests over UDP ("DHGET"/"DHPOST")
//! authenticated with WS-Security UsernameToken digests.
//!
//! Sockets are left unconnected and every read filters on the expected source,
//! so a late answer from another server can never be mistaken for the one we
//! wait for (the dh-p2p PoC could hang there).

use anyhow::{bail, Context, Result};
use base64::Engine;
use sha1::Digest;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{lookup_host, UdpSocket};
use tokio::time::{timeout_at, Instant};
use tracing::{debug, trace};

/// Client identity of the official apps, recovered by the dh-p2p project.
pub const EASY4IP_USER: &str = "cba1b29e32cb17aa46b8ff9e73c7f40b";
pub const EASY4IP_KEY: &str = "996103384cdf19179e19243e959bbf8b";

#[derive(Debug)]
pub struct Response {
    pub code: u16,
    pub status: String,
    pub body: String,
}

impl Response {
    /// Text of the first `<tag>...</tag>` in the body.
    pub fn tag(&self, tag: &str) -> Option<String> {
        xml_tag(&self.body, tag)
    }

    pub fn need_tag(&self, tag: &str) -> Result<String> {
        self.tag(tag)
            .with_context(|| format!("missing <{tag}> in response: {}", self.body))
    }
}

pub fn xml_tag(body: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = body.find(&open)? + open.len();
    let end = body[start..].find(&close)? + start;
    Some(body[start..end].to_string())
}

pub fn parse_response(raw: &str) -> Result<Response> {
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw, ""));
    let first = head.lines().next().context("empty response")?;
    let mut parts = first.splitn(3, ' ');
    let _version = parts.next();
    let code: u16 = parts
        .next()
        .context("no status code")?
        .parse()
        .context("bad status code")?;
    let status = parts.next().unwrap_or("").to_string();
    Ok(Response {
        code,
        status,
        body: body.to_string(),
    })
}

pub async fn resolve(host_port: &str) -> Result<SocketAddr> {
    lookup_host(host_port)
        .await
        .with_context(|| format!("resolve {host_port}"))?
        .find(|a| a.is_ipv4())
        .with_context(|| format!("no IPv4 address for {host_port}"))
}

pub fn parse_addr(s: &str) -> Result<SocketAddr> {
    s.trim()
        .parse()
        .with_context(|| format!("bad address {s:?}"))
}

/// A UDP socket speaking the signalling protocol.
pub struct Signal {
    pub sock: UdpSocket,
    cseq: Arc<AtomicU32>,
    user: String,
    key: String,
}

impl Signal {
    /// All sockets of one handshake must share `cseq`: the device ignores a request
    /// whose CSeq repeats an earlier one (p2p-channel vs relay-channel).
    pub async fn bind(user: &str, key: &str, cseq: Arc<AtomicU32>) -> Result<Self> {
        let sock = UdpSocket::bind("0.0.0.0:0").await?;
        Ok(Self {
            sock,
            cseq,
            user: user.into(),
            key: key.into(),
        })
    }

    pub fn local_port(&self) -> u16 {
        self.sock.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    pub fn into_socket(self) -> UdpSocket {
        self.sock
    }

    pub async fn send(&mut self, to: SocketAddr, path: &str, body: Option<&str>) -> Result<()> {
        let cseq = self.cseq.fetch_add(1, Ordering::SeqCst) + 1;
        let method = if body.is_some() { "DHPOST" } else { "DHGET" };
        let nonce: u32 = rand::random();
        let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let mut h = sha1::Sha1::new();
        h.update(format!("{nonce}{created}DHP2P:{}:{}", self.user, self.key));
        let digest = base64::engine::general_purpose::STANDARD.encode(h.finalize());
        let req = format!(
            "{method} {path} HTTP/1.1\r\n\
             CSeq: {}\r\n\
             Authorization: WSSE profile=\"UsernameToken\"\r\n\
             X-WSSE: UsernameToken Username=\"{}\", PasswordDigest=\"{digest}\", Nonce=\"{nonce}\", Created=\"{created}\"\r\n\
             \r\n{}",
            cseq,
            self.user,
            body.unwrap_or("")
        );
        debug!(%to, "{method} {path}");
        trace!("{req}");
        self.sock.send_to(req.as_bytes(), to).await?;
        Ok(())
    }

    /// Read the next signalling response coming from `from`, skipping provisional
    /// (1xx) answers when `final_only` is set.
    pub async fn read(
        &self,
        from: SocketAddr,
        wait: Duration,
        final_only: bool,
    ) -> Result<Response> {
        self.read_any(&[from], wait, final_only).await
    }

    /// Like `read`, accepting an answer from any of `from`.
    pub async fn read_any(
        &self,
        from: &[SocketAddr],
        wait: Duration,
        final_only: bool,
    ) -> Result<Response> {
        let deadline = Instant::now() + wait;
        let mut buf = vec![0u8; 8192];
        loop {
            let (n, src) = match timeout_at(deadline, self.sock.recv_from(&mut buf)).await {
                Ok(r) => r?,
                Err(_) => bail!("timeout waiting for {from:?}"),
            };
            if !from.contains(&src) {
                debug!(%src, expected = ?from, data = %String::from_utf8_lossy(&buf[..n.min(400)]), "ignoring datagram from unexpected source");
                continue;
            }
            let raw = String::from_utf8_lossy(&buf[..n]);
            if raw.starts_with("PTCP") {
                debug!(%src, "ignoring PTCP datagram during signalling");
                continue;
            }
            let res = parse_response(&raw)?;
            trace!(%src, "{raw}");
            debug!(%src, code = res.code, status = %res.status, "response");
            if final_only && res.code < 200 {
                continue;
            }
            return Ok(res);
        }
    }

    /// Send and wait for a final 2xx answer.
    pub async fn call(
        &mut self,
        to: SocketAddr,
        path: &str,
        body: Option<&str>,
        wait: Duration,
    ) -> Result<Response> {
        self.send(to, path, body).await?;
        let res = self
            .read(to, wait, true)
            .await
            .with_context(|| path.to_string())?;
        if res.code >= 300 {
            bail!("{path}: {} {}", res.code, res.status);
        }
        Ok(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        let r = parse_response(
            "HTTP/1.1 200 Server Nat Info!\r\nCSeq: 5\r\n\r\n<body><PubAddr>1.2.3.4:5</PubAddr></body>",
        )
        .unwrap();
        assert_eq!(r.code, 200);
        assert_eq!(r.status, "Server Nat Info!");
        assert_eq!(r.tag("PubAddr").unwrap(), "1.2.3.4:5");
        let r = parse_response("HTTP/1.1 100 Trying\r\nCSeq: 5\r\n\r\n").unwrap();
        assert_eq!(r.code, 100);
        assert!(r.tag("x").is_none());
    }
}
