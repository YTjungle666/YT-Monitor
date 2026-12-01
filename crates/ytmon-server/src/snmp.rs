//! SNMPv3 polling for switch interfaces (IF-MIB).
//!
//! One task per `[[switch]]`, each on its own interval. A failed poll writes
//! `switch.up=0` through `ingest_passive`, so a switch that stops answering
//! cannot keep its own liveness clock fresh.

use crate::config::SwitchCfg;
use crate::snmp_mib::{
    as_text, as_u64, auth_protocol, host_id, rate_bps, select_ports, target_addr, IF_DESCR,
    IF_HC_IN_OCTETS, IF_HC_OUT_OCTETS, IF_HIGH_SPEED, IF_IN_DISCARDS, IF_IN_ERRORS, IF_LAST_CHANGE,
    IF_OPER_STATUS, IF_OUT_DISCARDS, IF_OUT_ERRORS, M_IN_DISCARDS, M_IN_ERRORS, M_LAST_CHANGE,
    M_OPER_STATUS, M_OUT_DISCARDS, M_OUT_ERRORS, M_RX_BPS, M_SPEED, M_TX_BPS, M_UP,
};
use crate::store::Store;
use snmpify::client::{Client, Options};
use snmpify::usm::UsmUser;
use snmpify::{Oid, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use ytmon_core::{Batch, Sample};

/// ifIndex -> display name, shared with the trap receiver so a linkDown carries
/// the same `name` label as the poller's series.
pub type PortNames = Arc<RwLock<HashMap<String, HashMap<u32, String>>>>;

pub fn new_port_names() -> PortNames {
    Arc::new(RwLock::new(HashMap::new()))
}

#[derive(Debug, Default)]
struct PortWalk {
    name: Option<String>,
    in_octets: Option<u64>,
    out_octets: Option<u64>,
    oper_status: Option<u64>,
    speed_mbps: Option<u64>,
    in_errors: Option<u64>,
    out_errors: Option<u64>,
    in_discards: Option<u64>,
    out_discards: Option<u64>,
    last_change: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct PrevCounters {
    in_octets: u64,
    out_octets: u64,
    at: Instant,
}

fn build_user(sw: &SwitchCfg) -> anyhow::Result<UsmUser> {
    let Some(path) = &sw.auth_password_file else {
        return Ok(UsmUser::new(&sw.user));
    };
    let protocol = auth_protocol(&sw.auth_protocol).ok_or_else(|| {
        anyhow::anyhow!(
            "switch {}: unsupported auth_protocol {:?}",
            sw.name,
            sw.auth_protocol
        )
    })?;
    let raw = std::fs::read_to_string(path)?;
    let password = raw.trim_end_matches(['\n', '\r']);
    warn_if_not_private(path);
    UsmUser::new(&sw.user)
        .with_auth(protocol, password)
        .map_err(|e| anyhow::anyhow!("switch {}: auth password: {e}", sw.name))
}

#[cfg(unix)]
fn warn_if_not_private(path: &str) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            tracing::warn!(
                path,
                mode = format!("{mode:o}"),
                "password file is not mode 600"
            );
        }
    }
}

#[cfg(not(unix))]
fn warn_if_not_private(_path: &str) {}

async fn walk_column(client: &Client, column: &[u32]) -> Result<Vec<(u32, Value)>, String> {
    let vbs = client
        .walk_all(Oid::from_slice(column))
        .await
        .map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(vbs.len());
    for vb in vbs {
        let arcs = vb.oid.as_slice();
        if arcs.len() > column.len() && arcs.starts_with(column) {
            out.push((arcs[column.len()], vb.value));
        }
    }
    Ok(out)
}

async fn poll_once(
    target: &str,
    user: &UsmUser,
    options: Options,
    sw: &SwitchCfg,
) -> Result<BTreeMap<u32, PortWalk>, String> {
    let client = Client::connect(target, user.clone())
        .await
        .map_err(|e| format!("connect: {e}"))?
        .with_options(options);
    let mut rows: BTreeMap<u32, PortWalk> = BTreeMap::new();
    for (idx, v) in walk_column(&client, IF_DESCR).await? {
        rows.entry(idx).or_default().name = as_text(&v);
    }
    for (idx, v) in walk_column(&client, IF_OPER_STATUS).await? {
        rows.entry(idx).or_default().oper_status = as_u64(&v);
    }
    for (idx, v) in walk_column(&client, IF_HC_IN_OCTETS).await? {
        rows.entry(idx).or_default().in_octets = as_u64(&v);
    }
    for (idx, v) in walk_column(&client, IF_HC_OUT_OCTETS).await? {
        rows.entry(idx).or_default().out_octets = as_u64(&v);
    }
    for (idx, v) in walk_column(&client, IF_IN_ERRORS).await? {
        rows.entry(idx).or_default().in_errors = as_u64(&v);
    }
    for (idx, v) in walk_column(&client, IF_OUT_ERRORS).await? {
        rows.entry(idx).or_default().out_errors = as_u64(&v);
    }
    for (idx, v) in walk_column(&client, IF_IN_DISCARDS).await? {
        rows.entry(idx).or_default().in_discards = as_u64(&v);
    }
    for (idx, v) in walk_column(&client, IF_OUT_DISCARDS).await? {
        rows.entry(idx).or_default().out_discards = as_u64(&v);
    }
    for (idx, v) in walk_column(&client, IF_HIGH_SPEED).await? {
        rows.entry(idx).or_default().speed_mbps = as_u64(&v);
    }
    for (idx, v) in walk_column(&client, IF_LAST_CHANGE).await? {
        rows.entry(idx).or_default().last_change = as_u64(&v);
    }
    tracing::debug!(switch = %sw.name, ports = rows.len(), "snmp walk complete");
    Ok(rows)
}

fn port_sample(metric: &str, ts: i64, value: f64, ifindex: u32, name: &str) -> Sample {
    Sample::new(metric, ts, value)
        .label("ifindex", ifindex.to_string())
        .label("name", name.to_string())
}

fn push_port(
    batch: &mut Batch,
    ts: i64,
    ifindex: u32,
    row: &PortWalk,
    prev: Option<&PrevCounters>,
    now: Instant,
) {
    let name = row.name.clone().unwrap_or_else(|| ifindex.to_string());
    if let Some(v) = row.oper_status {
        batch.push(port_sample(M_OPER_STATUS, ts, v as f64, ifindex, &name));
    }
    if let Some(v) = row.speed_mbps {
        batch.push(port_sample(M_SPEED, ts, v as f64, ifindex, &name));
    }
    if let Some(v) = row.in_errors {
        batch.push(port_sample(M_IN_ERRORS, ts, v as f64, ifindex, &name));
    }
    if let Some(v) = row.out_errors {
        batch.push(port_sample(M_OUT_ERRORS, ts, v as f64, ifindex, &name));
    }
    if let Some(v) = row.in_discards {
        batch.push(port_sample(M_IN_DISCARDS, ts, v as f64, ifindex, &name));
    }
    if let Some(v) = row.out_discards {
        batch.push(port_sample(M_OUT_DISCARDS, ts, v as f64, ifindex, &name));
    }
    if let Some(v) = row.last_change {
        // TimeTicks are hundredths of a second; store seconds.
        batch.push(port_sample(
            M_LAST_CHANGE,
            ts,
            v as f64 / 100.0,
            ifindex,
            &name,
        ));
    }
    if let Some(prev) = prev {
        let elapsed = now.duration_since(prev.at).as_secs_f64();
        if let Some(v) = row
            .in_octets
            .and_then(|cur| rate_bps(Some(prev.in_octets), cur, elapsed))
        {
            batch.push(port_sample(M_RX_BPS, ts, v, ifindex, &name));
        }
        if let Some(v) = row
            .out_octets
            .and_then(|cur| rate_bps(Some(prev.out_octets), cur, elapsed))
        {
            batch.push(port_sample(M_TX_BPS, ts, v, ifindex, &name));
        }
    }
}

async fn record_up(
    store: &Store,
    sw: &SwitchCfg,
    host: &str,
    rows: &BTreeMap<u32, PortWalk>,
    prev: &mut HashMap<u32, PrevCounters>,
    names: &PortNames,
    ts: i64,
) {
    {
        let mut all = names.write().await;
        let entry = all.entry(host.to_string()).or_default();
        for (idx, row) in rows {
            if let Some(name) = &row.name {
                entry.insert(*idx, name.clone());
            }
        }
    }
    let descriptions: Vec<(u32, String)> = rows
        .iter()
        .map(|(i, r)| (*i, r.name.clone().unwrap_or_default()))
        .collect();
    let selected = select_ports(sw.ports.as_deref(), &descriptions);
    let now = Instant::now();
    let mut batch = Batch::new(host, None, 0);
    batch.push(Sample::new(M_UP, ts, 1.0));
    for idx in &selected {
        if let Some(row) = rows.get(idx) {
            push_port(&mut batch, ts, *idx, row, prev.get(idx), now);
        }
    }
    for idx in &selected {
        if let Some(row) = rows.get(idx) {
            if let (Some(i), Some(o)) = (row.in_octets, row.out_octets) {
                prev.insert(
                    *idx,
                    PrevCounters {
                        in_octets: i,
                        out_octets: o,
                        at: now,
                    },
                );
            }
        }
    }
    if let Err(e) = store.ingest(&batch) {
        tracing::error!(switch = %sw.name, error = %e, "snmp ingest failed");
    }
}

async fn poll_switch(store: Store, sw: SwitchCfg, names: PortNames) {
    let host = host_id(&sw.addr);
    let target = target_addr(&sw.addr);
    let user = match build_user(&sw) {
        Ok(u) => u,
        Err(e) => {
            tracing::error!(switch = %sw.name, error = %e, "snmp switch skipped");
            return;
        }
    };
    let options = Options {
        timeout: Duration::from_secs(sw.timeout_secs.max(1)),
        ..Options::default()
    };
    let mut tick = tokio::time::interval(Duration::from_secs(sw.interval_secs.max(10)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut prev: HashMap<u32, PrevCounters> = HashMap::new();

    loop {
        tick.tick().await;
        let ts = crate::probe::now();
        match poll_once(&target, &user, options, &sw).await {
            Ok(rows) => record_up(&store, &sw, &host, &rows, &mut prev, &names, ts).await,
            Err(e) => {
                tracing::warn!(switch = %sw.name, target = %target, error = %e, "snmp poll failed");
                let mut batch = Batch::new(host.clone(), None, 0);
                batch.push(Sample::new(M_UP, ts, 0.0));
                if let Err(e) = store.ingest_passive(&batch) {
                    tracing::error!(switch = %sw.name, error = %e, "snmp down sample failed");
                }
            }
        }
    }
}

/// Poll every configured switch until the process stops.
pub async fn run(store: Store, switches: Vec<SwitchCfg>, names: PortNames) {
    let mut tasks = tokio::task::JoinSet::new();
    for sw in switches {
        tasks.spawn(poll_switch(store.clone(), sw, names.clone()));
    }
    while tasks.join_next().await.is_some() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_labels_include_ifindex_and_name() {
        let sample = port_sample(M_RX_BPS, 10, 42.0, 15, "0/15");
        assert_eq!(sample.metric, M_RX_BPS);
        assert_eq!(
            sample.labels,
            vec![
                ("ifindex".to_string(), "15".to_string()),
                ("name".to_string(), "0/15".to_string())
            ]
        );
    }
}
