//! dahua-p2p-bridge: expose ports of a Dahua device that is only reachable by
//! serial number (Easy4IP P2P) as local TCP ports, e.g. RTSP for go2rtc / Home
//! Assistant. Keeps one relay session alive and rebuilds it when it dies.

mod cloud;
mod handshake;
mod health;
mod ptcp;
mod session;

use anyhow::{Context, Result};
use clap::Parser;
use health::Health;
use session::{Cmd, Session};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{error, info, warn};

#[derive(Parser, Debug, Clone)]
#[command(version, about)]
struct Args {
    /// Device serial number (the "ip" field of the DMSS QR code).
    #[arg(long, env = "DH_SERIAL")]
    serial: String,

    /// Forwards as [bind_addr:]local_port:device_port, comma separated.
    #[arg(
        long,
        env = "DH_FORWARD",
        default_value = "0.0.0.0:8554:554",
        value_delimiter = ','
    )]
    forward: Vec<String>,

    /// P2P cloud signalling server.
    #[arg(long, env = "DH_CLOUD", default_value = "www.easy4ipcloud.com:8800")]
    cloud: String,

    /// Declare the session dead after this many seconds without any datagram.
    #[arg(long, env = "DH_DEAD_AFTER", default_value_t = 20)]
    dead_after: u64,

    /// Max seconds a new client waits for the P2P session to come up.
    #[arg(long, env = "DH_CLIENT_WAIT", default_value_t = 30)]
    client_wait: u64,
}

struct Forward {
    bind: String,
    device_port: u16,
}

fn parse_forward(s: &str) -> Result<Forward> {
    let parts: Vec<&str> = s.trim().rsplitn(3, ':').collect();
    let (bind, device_port) = match parts.as_slice() {
        [dev, local] => (format!("0.0.0.0:{local}"), dev),
        [dev, local, addr] => (format!("{addr}:{local}"), dev),
        _ => anyhow::bail!("bad forward {s:?}, expected [addr:]local:remote"),
    };
    Ok(Forward {
        bind,
        device_port: device_port.parse().context("device port")?,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    // `dahua-p2p-bridge healthcheck`: used by the container HEALTHCHECK.
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        std::process::exit(health::check(&health::default_path()));
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();
    if args.serial.trim().is_empty() {
        anyhow::bail!("DH_SERIAL / --serial is empty");
    }

    let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>(4096);
    let (up_tx, up_rx) = watch::channel(false);

    for f in &args.forward {
        let f = parse_forward(f)?;
        let listener = TcpListener::bind(&f.bind)
            .await
            .with_context(|| format!("bind {}", f.bind))?;
        info!(listen = %f.bind, device_port = f.device_port, "forwarding");
        tokio::spawn(accept_loop(
            listener,
            f.device_port,
            cmd_tx.clone(),
            up_rx.clone(),
            Duration::from_secs(args.client_wait),
        ));
    }

    let health = Health::new();
    tokio::spawn(health::writer(health.clone(), health::default_path()));

    supervisor(args, cmd_rx, up_tx, health).await;
    Ok(())
}

/// Keep a P2P session alive forever.
async fn supervisor(
    args: Args,
    mut cmd_rx: mpsc::Receiver<Cmd>,
    up: watch::Sender<bool>,
    health: Health,
) {
    let mut backoff = Duration::from_secs(1);
    loop {
        info!("connecting to device via Easy4IP relay");
        let started = std::time::Instant::now();
        match tokio::time::timeout(
            Duration::from_secs(45),
            handshake::relay(&args.cloud, &args.serial),
        )
        .await
        {
            Ok(Ok(est)) => {
                info!(took = ?started.elapsed(), "session up");
                let _ = up.send(true);
                health.set_up();
                let session = Session::new(est, Duration::from_secs(args.dead_after));
                let res = session.run(&mut cmd_rx).await;
                let _ = up.send(false);
                match res {
                    Ok(()) => return,
                    Err(e) => {
                        warn!("session lost: {e:#}");
                        health.set_down(&format!("session lost: {e:#}"));
                    }
                }
                if started.elapsed() > Duration::from_secs(60) {
                    backoff = Duration::from_secs(1);
                }
            }
            Ok(Err(e)) => {
                error!("handshake failed: {e:#}");
                health.set_down(&format!("handshake failed: {e:#}"));
            }
            Err(_) => {
                error!("handshake timed out");
                health.set_down("handshake timed out");
            }
        }
        // Drop commands that belonged to the dead session.
        while cmd_rx.try_recv().is_ok() {}
        info!(?backoff, "reconnecting");
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

async fn accept_loop(
    listener: TcpListener,
    device_port: u16,
    cmd_tx: mpsc::Sender<Cmd>,
    up: watch::Receiver<bool>,
    client_wait: Duration,
) {
    loop {
        let (stream, addr) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                warn!("accept: {e}");
                continue;
            }
        };
        let cmd_tx = cmd_tx.clone();
        let mut up = up.clone();
        tokio::spawn(async move {
            info!(%addr, device_port, "client connected");
            if let Err(e) = handle_client(stream, device_port, cmd_tx, &mut up, client_wait).await {
                info!(%addr, "client finished: {e:#}");
            } else {
                info!(%addr, "client finished");
            }
        });
    }
}

async fn handle_client(
    mut stream: TcpStream,
    device_port: u16,
    cmd_tx: mpsc::Sender<Cmd>,
    up: &mut watch::Receiver<bool>,
    client_wait: Duration,
) -> Result<()> {
    stream.set_nodelay(true).ok();
    tokio::time::timeout(client_wait, up.wait_for(|v| *v))
        .await
        .context("P2P session not available")??;

    let realm: u32 = rand::random();
    let (to_client, mut from_session) = mpsc::channel::<Vec<u8>>(4096);
    let (opened_tx, opened_rx) = oneshot::channel();
    cmd_tx
        .send(Cmd::Open {
            realm,
            port: device_port,
            to_client,
            opened: opened_tx,
        })
        .await?;
    let opened = tokio::time::timeout(Duration::from_secs(15), opened_rx).await;
    if !matches!(opened, Ok(Ok(()))) {
        let _ = cmd_tx.send(Cmd::Close { realm }).await;
        anyhow::bail!("device did not accept connection to port {device_port}");
    }

    let (mut rd, mut wr) = stream.split();
    let mut buf = vec![0u8; 16384];
    let res: Result<()> = async {
        loop {
            tokio::select! {
                n = rd.read(&mut buf) => {
                    let n = n?;
                    if n == 0 { return Ok(()); }
                    cmd_tx.send(Cmd::Data { realm, data: buf[..n].to_vec() }).await?;
                }
                data = from_session.recv() => {
                    match data {
                        Some(d) => wr.write_all(&d).await?,
                        None => anyhow::bail!("tunnel closed"),
                    }
                }
            }
        }
    }
    .await;
    let _ = cmd_tx.send(Cmd::Close { realm }).await;
    res
}
