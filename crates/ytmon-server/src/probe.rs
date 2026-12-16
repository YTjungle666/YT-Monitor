//! Active probes for targets that cannot run an agent (Windows VM, NAS with
//! SSH closed, services behind a port).
//!
//! ICMP goes through the system `ping` binary rather than a raw socket: on
//! Alpine the binary is always there, it needs no CAP_NET_RAW in the server,
//! and the failure mode (no ping binary) is visible rather than silent.

use crate::store::Store;
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use ytmon_core::{Batch, Sample};

fn default_timeout() -> u64 {
    3
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Icmp,
    Tcp,
    Http,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Icmp => "icmp",
            Kind::Tcp => "tcp",
            Kind::Http => "http",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProbeCfg {
    /// Label for this probe. Used as the series host only when `node_id` is
    /// absent, so a probe aimed at a guest can share that guest's identity.
    pub name: String,
    /// Series identity, e.g. `vm:1144`. Without it the probe gets its own row in
    /// the dashboard, which is how probe data ended up under a stale name after
    /// the identity migration.
    #[serde(default)]
    pub node_id: Option<String>,
    pub kind: Kind,
    /// host:port or bare host for tcp/icmp
    #[serde(default)]
    pub addr: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// For http: status codes outside 200..300 are still "up" unless this is set.
    #[serde(default)]
    pub expect_status: Option<u16>,
}

pub struct Outcome {
    pub up: bool,
    pub latency_ms: f64,
    pub status: Option<u16>,
    pub detail: String,
}

pub async fn run(
    store: Store,
    probes: Vec<ProbeCfg>,
    interval_secs: u64,
    guests: std::sync::Arc<tokio::sync::RwLock<Vec<crate::pve::Guest>>>,
    pve_enabled: bool,
    pve_ready: Arc<AtomicBool>,
) {
    if probes.is_empty() {
        tracing::info!("no probes configured");
        return;
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        // The reverse proxy and the PVE API both present self-signed certs.
        .danger_accept_invalid_certs(true)
        .build()
        .expect("http client");

    // The guest cache starts empty and a failed discovery leaves it that way.
    // A probe without an explicit node_id cannot resolve until discovery has
    // succeeded once, so skip it rather than write its raw name — that name is
    // exactly the phantom host the PVE reap can never clear. Read the readiness
    // flag, not the cache: an empty cache cannot be told apart from a cold one.
    let mut last_warn: Vec<Option<Instant>> = vec![None; probes.len()];
    let mut validated = false;
    let mut tick = tokio::time::interval(Duration::from_secs(interval_secs.max(10)));
    loop {
        tick.tick().await;
        let ts = now();
        let ready = pve_enabled && pve_ready.load(Ordering::Relaxed);
        let g = guests.read().await;
        // I4: once discovery is usable, warn about probes that still cannot be
        // resolved, so a name typo surfaces instead of a probe that never runs.
        if ready && !validated {
            validate_probes(&probes, &g);
            validated = true;
        }
        let targets: Vec<Option<String>> = probes
            .iter()
            .map(|p| resolve_target(p, &g, pve_enabled, ready))
            .collect();
        drop(g);
        for (i, (p, target)) in probes.iter().zip(targets).enumerate() {
            let Some(target) = target else {
                if should_warn(&mut last_warn[i]) {
                    tracing::warn!(
                        probe = %p.name,
                        "probe skipped: name matches no unique PVE guest \
                         (PVE discovery not ready or guest not found)"
                    );
                }
                continue;
            };
            let o = execute(&client, p).await;
            let kind = p.kind.as_str();
            let mut b = Batch::new(target, None, 0);
            b.push(Sample::new("probe.up", ts, if o.up { 1.0 } else { 0.0 }).label("kind", kind));
            b.push(Sample::new("probe.latency_ms", ts, o.latency_ms).label("kind", kind));
            if let Some(s) = o.status {
                b.push(Sample::new("probe.http_status", ts, f64::from(s)).label("kind", kind));
            }
            if !o.up {
                tracing::warn!(probe = %p.name, kind, detail = %o.detail, "probe down");
            }
            // A probe that answered proves the host is up; one that did not is
            // only an observation — it must not reset the liveness clock, or a
            // host that has been dark for days reads as online forever.
            let outcome = if o.up {
                store.ingest(&b)
            } else {
                store.ingest_passive(&b)
            };
            if let Err(e) = outcome {
                tracing::error!(probe = %p.name, error = %e, "probe ingest failed");
            }
        }
    }
}

/// Decide the series identity for one probe this tick.
///
/// Explicit `node_id` always wins and needs no discovery. Otherwise, with PVE
/// enabled, a probe is written only under the identity its name uniquely
/// resolves to — never under its raw name, which would split into a phantom
/// host that reap cannot clear. With discovery off, the name is the only
/// identity available and is used as-is.
fn resolve_target(
    probe: &ProbeCfg,
    guests: &[crate::pve::Guest],
    pve_enabled: bool,
    ready: bool,
) -> Option<String> {
    if let Some(id) = probe.node_id.as_deref().filter(|s| !s.is_empty()) {
        return Some(id.to_string());
    }
    if !pve_enabled {
        return Some(probe.name.clone());
    }
    if !ready {
        return None;
    }
    crate::pve::resolve_name(guests, &probe.name)
}

/// Warn once, after the first usable discovery, for every probe that has no
/// `node_id` and no unique guest match: it will keep being skipped.
fn validate_probes(probes: &[ProbeCfg], guests: &[crate::pve::Guest]) {
    for p in probes {
        if p.node_id.as_deref().is_some_and(|s| !s.is_empty()) {
            continue;
        }
        if crate::pve::resolve_name(guests, &p.name).is_none() {
            tracing::warn!(
                probe = %p.name,
                "probe has no node_id and its name matches no unique PVE guest; \
                 it will be skipped until the guest appears or node_id is set"
            );
        }
    }
}

/// Skip-warning throttle window: one WARN per probe per 5 minutes.
const SKIP_WARN_WINDOW: Duration = Duration::from_secs(300);

/// Throttle a repeated skip warning to once per window, so a permanently
/// unresolvable probe does not WARN every tick. Log throttling only; it never
/// changes what is probed or stored.
fn should_warn(last: &mut Option<Instant>) -> bool {
    match *last {
        Some(t) if t.elapsed() < SKIP_WARN_WINDOW => false,
        _ => {
            *last = Some(Instant::now());
            true
        }
    }
}

async fn execute(client: &reqwest::Client, p: &ProbeCfg) -> Outcome {
    match p.kind {
        Kind::Icmp => icmp(p).await,
        Kind::Tcp => tcp(p).await,
        Kind::Http => http(client, p).await,
    }
}

async fn icmp(p: &ProbeCfg) -> Outcome {
    let Some(host) = p.addr.as_deref() else {
        return down(0.0, "missing addr");
    };
    let start = Instant::now();
    let out = tokio::process::Command::new("ping")
        .args(["-c", "1", "-W", &p.timeout_secs.to_string(), host])
        .output()
        .await;
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    match out {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout);
            let ms = parse_ping_rtt(&text).unwrap_or(elapsed);
            Outcome {
                up: true,
                latency_ms: ms,
                status: None,
                detail: "ok".into(),
            }
        }
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr)
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            down(
                elapsed,
                if err.is_empty() {
                    "no reply".to_string()
                } else {
                    err
                },
            )
        }
        Err(e) => down(elapsed, format!("ping unavailable: {e}")),
    }
}

/// busybox prints `seq=0 ttl=64 time=0.412 ms`; iputils prints
/// `time=0.412 ms` too, so both are covered.
fn parse_ping_rtt(text: &str) -> Option<f64> {
    for line in text.lines() {
        if let Some(idx) = line.find("time=") {
            let rest = &line[idx + 5..];
            let num: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if let Ok(v) = num.parse::<f64>() {
                return Some(v);
            }
        }
    }
    None
}

async fn tcp(p: &ProbeCfg) -> Outcome {
    let Some(addr) = p.addr.as_deref() else {
        return down(0.0, "missing addr");
    };
    let start = Instant::now();
    let fut = tokio::net::TcpStream::connect(addr);
    match tokio::time::timeout(Duration::from_secs(p.timeout_secs.max(1)), fut).await {
        Ok(Ok(_)) => Outcome {
            up: true,
            latency_ms: start.elapsed().as_secs_f64() * 1000.0,
            status: None,
            detail: "connected".into(),
        },
        Ok(Err(e)) => down(start.elapsed().as_secs_f64() * 1000.0, e.to_string()),
        Err(_) => down(
            p.timeout_secs as f64 * 1000.0,
            format!("timeout {}s", p.timeout_secs),
        ),
    }
}

async fn http(client: &reqwest::Client, p: &ProbeCfg) -> Outcome {
    let Some(url) = p.url.as_deref() else {
        return down(0.0, "missing url");
    };
    let start = Instant::now();
    match client.get(url).send().await {
        Ok(resp) => {
            let code = resp.status().as_u16();
            let up = match p.expect_status {
                Some(want) => code == want,
                None => (200..400).contains(&code),
            };
            Outcome {
                up,
                latency_ms: start.elapsed().as_secs_f64() * 1000.0,
                status: Some(code),
                detail: format!("HTTP {code}"),
            }
        }
        Err(e) => down(start.elapsed().as_secs_f64() * 1000.0, e.to_string()),
    }
}

fn down(latency_ms: f64, detail: impl Into<String>) -> Outcome {
    Outcome {
        up: false,
        latency_ms,
        status: None,
        detail: detail.into(),
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pve::Guest;

    fn guest(vmid: u32, name: &str, kind: &str, status: &str) -> Guest {
        Guest {
            vmid,
            name: name.into(),
            kind: kind.into(),
            status: status.into(),
            maxmem: 0,
            maxdisk: 0,
            uptime: 0,
        }
    }

    fn probe(name: &str, node_id: Option<&str>) -> ProbeCfg {
        ProbeCfg {
            name: name.into(),
            node_id: node_id.map(str::to_string),
            kind: Kind::Tcp,
            addr: Some("127.0.0.1:1".into()),
            url: None,
            timeout_secs: 1,
            expect_status: None,
        }
    }

    #[test]
    fn explicit_node_id_wins_without_discovery() {
        let p = probe("YT-WIN10", Some("vm:1144"));
        assert_eq!(
            resolve_target(&p, &[], true, false).as_deref(),
            Some("vm:1144")
        );
    }

    #[test]
    fn name_resolves_to_the_running_guest_identity() {
        let p = probe("YT-FnOS", None);
        let guests = vec![
            guest(200, "YT-FnOS", "qemu", "stopped"),
            guest(1233, "YT-FnOS", "qemu", "running"),
        ];
        assert_eq!(
            resolve_target(&p, &guests, true, true).as_deref(),
            Some("vm:1233")
        );
    }

    #[test]
    fn unresolved_name_is_skipped_not_fallen_back_to_raw_name() {
        let p = probe("YT-WIN10", None);
        let guests = vec![guest(413, "YT-Monitor", "lxc", "running")];
        assert_eq!(resolve_target(&p, &guests, true, true), None);
        // Cold cache: same outcome, never a raw-name row.
        assert_eq!(resolve_target(&p, &[], true, false), None);
    }

    #[test]
    fn pve_disabled_falls_back_to_the_raw_name() {
        let p = probe("YT-WIN10", None);
        assert_eq!(
            resolve_target(&p, &[], false, false).as_deref(),
            Some("YT-WIN10")
        );
    }

    #[test]
    fn not_ready_skips_even_with_a_warm_cache() {
        let p = probe("YT-FnOS", None);
        let guests = vec![guest(1233, "YT-FnOS", "qemu", "running")];
        assert_eq!(resolve_target(&p, &guests, true, false), None);
    }
}
