//! Health reporting for container healthchecks.
//!
//! The running bridge rewrites a small status file every few seconds:
//! `<up|down> <written_unix> <since_unix> <detail>`. `dahua-p2p-bridge healthcheck`
//! reads it and exits 0 (healthy) or 1 (unhealthy). A file that stops being
//! rewritten means the process is stuck, which also counts as unhealthy.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::warn;

/// Rewrite interval of the status file.
const WRITE_EVERY: Duration = Duration::from_secs(5);
/// A status file older than this means the bridge is not running or is hung.
pub const STALE_AFTER_SECS: u64 = 30;

pub fn default_path() -> PathBuf {
    std::env::var_os("DH_HEALTH_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("dahua-p2p-bridge.health"))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

struct State {
    up: bool,
    since: u64,
    detail: String,
}

/// Shared session state, updated by the supervisor.
#[derive(Clone)]
pub struct Health(Arc<Mutex<State>>);

impl Health {
    pub fn new() -> Self {
        Health(Arc::new(Mutex::new(State {
            up: false,
            since: now(),
            detail: "starting".into(),
        })))
    }

    pub fn set_up(&self) {
        let mut s = self.0.lock().unwrap();
        if !s.up {
            s.up = true;
            s.since = now();
        }
        s.detail.clear();
    }

    pub fn set_down(&self, detail: &str) {
        let mut s = self.0.lock().unwrap();
        if s.up {
            s.up = false;
            s.since = now();
        }
        // One line, whatever the error looked like.
        s.detail = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    }

    fn render(&self, written: u64) -> String {
        let s = self.0.lock().unwrap();
        format!(
            "{} {} {} {}\n",
            if s.up { "up" } else { "down" },
            written,
            s.since,
            s.detail
        )
    }
}

fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)
}

/// Keep the status file current. Runs forever.
pub async fn writer(health: Health, path: PathBuf) {
    let mut warned = false;
    loop {
        if let Err(e) = write_atomic(&path, &health.render(now())) {
            if !warned {
                warn!(path = %path.display(), "cannot write health file: {e}");
                warned = true;
            }
        }
        tokio::time::sleep(WRITE_EVERY).await;
    }
}

/// Judge a status file's content at time `now`.
pub fn evaluate(content: &str, now: u64) -> Result<String, String> {
    let mut parts = content.trim_end().splitn(4, ' ');
    let (Some(state), Some(written), Some(since)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err("malformed health file".into());
    };
    let detail = parts.next().unwrap_or("");
    let (Ok(written), Ok(since)) = (written.parse::<u64>(), since.parse::<u64>()) else {
        return Err("malformed health file".into());
    };
    let age = now.saturating_sub(written);
    if age > STALE_AFTER_SECS {
        return Err(format!(
            "health file not updated for {age}s (bridge stopped or hung)"
        ));
    }
    let for_secs = now.saturating_sub(since);
    match state {
        "up" => Ok(format!("P2P session up for {for_secs}s")),
        "down" => Err(format!("P2P session down for {for_secs}s: {detail}")),
        other => Err(format!("unknown state {other:?}")),
    }
}

/// `dahua-p2p-bridge healthcheck`: print a one-line verdict, return the exit code.
pub fn check(path: &Path) -> i32 {
    let verdict = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))
        .and_then(|c| evaluate(&c, now()));
    match verdict {
        Ok(msg) => {
            println!("healthy: {msg}");
            0
        }
        Err(msg) => {
            println!("unhealthy: {msg}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdicts() {
        assert_eq!(
            evaluate("up 1000 900 \n", 1005),
            Ok("P2P session up for 105s".into())
        );
        let down = evaluate("down 1000 990 handshake failed: device offline\n", 1002).unwrap_err();
        assert!(
            down.contains("down for 12s") && down.contains("device offline"),
            "{down}"
        );
        let stale = evaluate("up 1000 900 \n", 1031).unwrap_err();
        assert!(stale.contains("not updated for 31s"), "{stale}");
        assert!(evaluate("garbage", 1000).is_err());
    }

    #[test]
    fn render_roundtrip() {
        let h = Health::new();
        h.set_down("handshake failed:\n  timeout");
        assert!(evaluate(&h.render(now()), now())
            .unwrap_err()
            .ends_with("handshake failed: timeout"));
        h.set_up();
        assert!(evaluate(&h.render(now()), now()).is_ok());
    }
}
