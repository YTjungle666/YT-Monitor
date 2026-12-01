//! SNMPv3 trap receiver: linkDown/linkUp become per-port flap counters.
//!
//! The listener accepts the configured USM user, normally with SHA
//! authentication; a user without a password file still works as
//! noAuthNoPriv for older setups.

use crate::snmp::PortNames;
use crate::snmp_mib::{host_id, M_FLAPS};
use crate::store::Store;
use snmpify::engine::LocalEngine;
use snmpify::notification::{Notification, NotificationReceiver};
use snmpify::usm::UsmUser;
use snmpify::{Oid, VarBind};
use std::collections::HashMap;
use ytmon_core::{Batch, Sample};

const LINK_DOWN_OID: &[u32] = &[1, 3, 6, 1, 6, 3, 1, 1, 5, 3];
const LINK_UP_OID: &[u32] = &[1, 3, 6, 1, 6, 3, 1, 1, 5, 4];
const IF_INDEX_COLUMN: &[u32] = &[1, 3, 6, 1, 2, 1, 2, 2, 1, 1];
/// Stable local engine id for the trap listener. Traps are unconfirmed, so the
/// receiver's id only matters for informs (which this listener does not send).
const TRAP_ENGINE_ID: &[u8] = &[
    0x80, 0x00, 0x00, 0x00, 0x05, b'y', b't', b'm', b'o', b'n', 0, 0, 1,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Down,
    Up,
}

impl LinkKind {
    fn as_str(self) -> &'static str {
        match self {
            LinkKind::Down => "linkDown",
            LinkKind::Up => "linkUp",
        }
    }
}

pub fn classify(oid: &Oid) -> Option<LinkKind> {
    match oid.as_slice() {
        LINK_DOWN_OID => Some(LinkKind::Down),
        LINK_UP_OID => Some(LinkKind::Up),
        _ => None,
    }
}

/// `ifIndex` from a varbind whose OID is `ifIndex.<index>`.
pub fn ifindex_from(varbinds: &[VarBind]) -> Option<u32> {
    varbinds.iter().find_map(|vb| {
        let arcs = vb.oid.as_slice();
        (arcs.len() == IF_INDEX_COLUMN.len() + 1 && arcs.starts_with(IF_INDEX_COLUMN))
            .then(|| arcs[IF_INDEX_COLUMN.len()])
    })
}

type FlapKey = (String, u32);

/// Trap counters survive a restart: the last stored flap value per port is the
/// baseline, so a reboot does not make every port look freshly reset.
fn load_flaps(store: &Store) -> HashMap<FlapKey, u64> {
    let mut out = HashMap::new();
    let rows = match store.all_latest() {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "trap: could not preload flap counters");
            return out;
        }
    };
    for (key, value) in rows {
        let Some((host, rest)) = key.split_once('|') else {
            continue;
        };
        if !host.starts_with("switch:") {
            continue;
        }
        let (metric, labels) = rest.split_once('|').unwrap_or((rest, ""));
        if metric != M_FLAPS {
            continue;
        }
        let ifindex = labels
            .split(',')
            .filter_map(|p| p.split_once('='))
            .find_map(|(k, v)| (k == "ifindex").then(|| v.parse::<u32>().ok()).flatten());
        if let Some(ifindex) = ifindex {
            out.insert((host.to_string(), ifindex), value.max(0.0) as u64);
        }
    }
    out
}

async fn handle(
    store: &Store,
    names: &PortNames,
    flaps: &mut HashMap<FlapKey, u64>,
    note: Notification,
) {
    let Some(kind) = classify(&note.trap_oid) else {
        tracing::debug!(trap = %note.trap_oid, source = %note.source, "ignored trap");
        return;
    };
    // A flap is one loss of link; linkUp is the recovery half of the same
    // event and must not increment the counter a second time.
    if kind == LinkKind::Up {
        return;
    }
    let Some(ifindex) = ifindex_from(&note.varbinds) else {
        tracing::warn!(trap = %note.trap_oid, source = %note.source, "link trap without ifIndex");
        return;
    };
    let host = host_id(&note.source.ip().to_string());
    let name = {
        let all = names.read().await;
        all.get(&host)
            .and_then(|m| m.get(&ifindex))
            .cloned()
            .unwrap_or_else(|| ifindex.to_string())
    };
    let key = (host.clone(), ifindex);
    let count = flaps.entry(key).or_insert(0);
    *count += 1;
    let ts = crate::probe::now();
    let mut batch = Batch::new(host.clone(), None, 0);
    batch.push(
        Sample::new(M_FLAPS, ts, *count as f64)
            .label("ifindex", ifindex.to_string())
            .label("name", name.clone()),
    );
    match store.ingest(&batch) {
        Ok(_) => tracing::info!(
            switch = %host,
            ifindex,
            port = %name,
            kind = kind.as_str(),
            flaps = *count,
            "link state change"
        ),
        Err(e) => tracing::error!(switch = %host, ifindex, error = %e, "trap sample failed"),
    }
}

/// Build the USM user from the trap credentials. A missing password file
/// deliberately falls back to noAuthNoPriv, matching an older switch setup.
fn build_user(user: &str, protocol: &str, password_file: Option<&str>) -> anyhow::Result<UsmUser> {
    let Some(path) = password_file else {
        return Ok(UsmUser::new(user));
    };
    let protocol = crate::snmp_mib::auth_protocol(protocol)
        .ok_or_else(|| anyhow::anyhow!("unsupported trap auth_protocol {protocol:?}"))?;
    let raw = std::fs::read_to_string(path)?;
    let password = raw.trim_end_matches(['\n', '\r']);
    UsmUser::new(user)
        .with_auth(protocol, password)
        .map_err(|e| anyhow::anyhow!("trap auth password: {e}"))
}

/// Bind and serve the trap socket. A bind failure (missing permission for
/// port 162) is logged and ends this worker; the rest of the server keeps
/// running.
pub async fn run(
    store: Store,
    bind: String,
    user: String,
    auth_protocol: String,
    auth_password_file: Option<String>,
    names: PortNames,
) {
    let usm_user = match build_user(&user, &auth_protocol, auth_password_file.as_deref()) {
        Ok(u) => u,
        Err(e) => {
            tracing::error!(user = %user, error = %e, "trap listener disabled");
            return;
        }
    };
    let engine = LocalEngine::new(TRAP_ENGINE_ID.to_vec()).with_user(usm_user);
    let mut rx = match NotificationReceiver::bind(&bind).await {
        Ok(rx) => rx.with_engine(engine),
        Err(e) => {
            tracing::error!(bind = %bind, error = %e, "trap listener could not bind");
            return;
        }
    };
    tracing::info!(bind = %bind, user = %user, "snmp trap listener enabled");
    let mut flaps = load_flaps(&store);
    loop {
        match rx.recv().await {
            Ok(note) => handle(&store, &names, &mut flaps, note).await,
            Err(e) => {
                tracing::error!(error = %e, "trap receiver stopped");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snmpify::Value;

    fn oid(s: &str) -> Oid {
        s.parse().expect("oid")
    }

    #[test]
    fn classifies_link_traps_only() {
        assert_eq!(classify(&oid("1.3.6.1.6.3.1.1.5.3")), Some(LinkKind::Down));
        assert_eq!(classify(&oid("1.3.6.1.6.3.1.1.5.4")), Some(LinkKind::Up));
        assert_eq!(classify(&oid("1.3.6.1.6.3.1.1.5.1")), None);
    }

    #[test]
    fn extracts_ifindex_from_varbinds() {
        let vbs = vec![
            VarBind::new(oid("1.3.6.1.2.1.2.2.1.1.15"), Value::Integer(15)),
            VarBind::new(oid("1.3.6.1.2.1.2.2.1.7.15"), Value::Integer(1)),
        ];
        assert_eq!(ifindex_from(&vbs), Some(15));
        assert_eq!(ifindex_from(&[]), None);
    }
}
