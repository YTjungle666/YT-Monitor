//! Aggregation for `GET /api/switch`.
//!
//! The poller and the trap receiver both write ordinary series under
//! `switch:<ip>`, so the API is a pure projection of `all_latest` plus the
//! configured switch names. Keeping it separate from `snmp.rs` keeps the wire
//! polling code and the response shape from growing into each other.

use crate::config::SwitchCfg;
use crate::snmp_mib::host_id;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Online when the last successful poll/trap is at most three intervals old.
pub const ONLINE_WINDOW_SECS: i64 = 180;

#[derive(Debug, Default, Clone, Serialize, PartialEq)]
pub struct PortView {
    pub ifindex: u32,
    pub name: String,
    pub oper_status: Option<i64>,
    pub speed_mbps: Option<f64>,
    pub rx_bps: Option<f64>,
    pub tx_bps: Option<f64>,
    pub in_errors: Option<f64>,
    pub out_errors: Option<f64>,
    pub in_discards: Option<f64>,
    pub out_discards: Option<f64>,
    pub last_change: Option<f64>,
    pub flaps: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SwitchView {
    pub node_id: String,
    pub name: String,
    pub ip: String,
    pub online: bool,
    pub ports: Vec<PortView>,
}

fn apply_metric(port: &mut PortView, metric: &str, value: f64) {
    match metric {
        "switch.port.oper_status" => port.oper_status = Some(value as i64),
        "switch.port.speed_mbps" => port.speed_mbps = Some(value),
        "switch.port.rx_bps" => port.rx_bps = Some(value),
        "switch.port.tx_bps" => port.tx_bps = Some(value),
        "switch.port.in_errors" => port.in_errors = Some(value),
        "switch.port.out_errors" => port.out_errors = Some(value),
        "switch.port.in_discards" => port.in_discards = Some(value),
        "switch.port.out_discards" => port.out_discards = Some(value),
        "switch.port.last_change" => port.last_change = Some(value),
        "switch.port.flaps" => port.flaps = Some(value.max(0.0) as u64),
        _ => {}
    }
}

fn parse_labels(raw: &str) -> Vec<(&str, &str)> {
    raw.split(['|', ','])
        .filter_map(|p| p.split_once('='))
        .collect()
}

/// Project switch series into the API shape.
///
/// Configured switches come first in config order, even before their first
/// poll, so a freshly started server still lists them. Series hosts that are
/// not in the config are appended rather than hidden.
fn collect_ports(all: &[(String, f64)]) -> BTreeMap<String, BTreeMap<u32, PortView>> {
    let mut by_host: BTreeMap<String, BTreeMap<u32, PortView>> = BTreeMap::new();
    for (key, value) in all {
        let Some((host, rest)) = key.split_once('|') else {
            continue;
        };
        if !host.starts_with("switch:") {
            continue;
        }
        let (metric, labels) = rest.split_once('|').unwrap_or((rest, ""));
        if !metric.starts_with("switch.port.") {
            continue;
        }
        let mut ifindex = None;
        let mut name = String::new();
        for (k, v) in parse_labels(labels) {
            match k {
                "ifindex" => ifindex = v.parse::<u32>().ok(),
                "name" => name = v.to_string(),
                _ => {}
            }
        }
        let Some(ifindex) = ifindex else {
            continue;
        };
        let port = by_host
            .entry(host.to_string())
            .or_default()
            .entry(ifindex)
            .or_insert_with(|| PortView {
                ifindex,
                ..PortView::default()
            });
        if !name.is_empty() {
            // Series identity keeps the raw ifDescr; the dashboard shows the
            // compact slot/port form.
            port.name = crate::snmp_mib::port_label(&name, ifindex);
        }
        apply_metric(port, metric, *value);
    }
    by_host
}

fn make_view(
    host: String,
    name: String,
    mut ports: BTreeMap<u32, PortView>,
    online: bool,
) -> SwitchView {
    // A port with no trap yet has zero flaps, not "unknown".
    for port in ports.values_mut() {
        port.flaps.get_or_insert(0);
    }
    SwitchView {
        ip: host.trim_start_matches("switch:").to_string(),
        node_id: host,
        name,
        online,
        ports: ports.into_values().collect(),
    }
}

pub fn aggregate(
    all: &[(String, f64)],
    switches: &[SwitchCfg],
    seen: &HashMap<String, i64>,
    now: i64,
) -> Vec<SwitchView> {
    let mut by_host = collect_ports(all);

    let online = |host: &str| {
        seen.get(host)
            .is_some_and(|t| now.saturating_sub(*t) <= ONLINE_WINDOW_SECS)
    };

    let mut out = Vec::with_capacity(switches.len());
    let mut used = HashSet::with_capacity(switches.len());
    for sw in switches {
        let host = host_id(&sw.addr);
        used.insert(host.clone());
        let mut ports = by_host.remove(&host).unwrap_or_default();
        // A configured port list is the operator's minimum view; a port that
        // has not answered yet still gets a row with empty metrics.
        for index in sw.ports.iter().flatten() {
            ports.entry(*index).or_insert_with(|| PortView {
                ifindex: *index,
                ..PortView::default()
            });
        }
        out.push(make_view(
            host.clone(),
            sw.name.clone(),
            ports,
            online(&host),
        ));
    }
    for (host, ports) in by_host {
        if used.contains(&host) {
            continue;
        }
        let name = host.trim_start_matches("switch:").to_string();
        out.push(make_view(host.clone(), name, ports, online(&host)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sw(name: &str, addr: &str, ports: Option<Vec<u32>>) -> SwitchCfg {
        SwitchCfg {
            name: name.to_string(),
            addr: addr.to_string(),
            user: "monitor".to_string(),
            auth_protocol: "sha1".to_string(),
            auth_password_file: None,
            interval_secs: 60,
            ports,
            timeout_secs: 3,
        }
    }

    #[test]
    fn aggregates_ports_by_host_and_marks_online() {
        let all = vec![
            ("switch:192.0.2.10|switch.up".to_string(), 1.0),
            (
                "switch:192.0.2.10|switch.port.oper_status|ifindex=1,name=0/1".to_string(),
                1.0,
            ),
            (
                "switch:192.0.2.10|switch.port.rx_bps|ifindex=1,name=0/1".to_string(),
                8000.0,
            ),
            (
                "switch:192.0.2.10|switch.port.flaps|ifindex=1,name=0/1".to_string(),
                4.0,
            ),
            (
                "switch:192.0.2.10|switch.port.oper_status|ifindex=2,name=0/2".to_string(),
                2.0,
            ),
        ];
        let mut seen = HashMap::new();
        seen.insert("switch:192.0.2.10".to_string(), 1_000);
        let views = aggregate(&all, &[sw("core", "192.0.2.10:161", None)], &seen, 1_120);
        assert_eq!(views.len(), 1);
        let v = &views[0];
        assert_eq!(v.node_id, "switch:192.0.2.10");
        assert_eq!(v.name, "core");
        assert_eq!(v.ip, "192.0.2.10");
        assert!(v.online);
        assert_eq!(v.ports.len(), 2);
        assert_eq!(v.ports[0].ifindex, 1);
        assert_eq!(v.ports[0].name, "0/1");
        assert_eq!(v.ports[0].oper_status, Some(1));
        assert_eq!(v.ports[0].rx_bps, Some(8000.0));
        assert_eq!(v.ports[0].flaps, Some(4));
        assert_eq!(v.ports[1].oper_status, Some(2));
    }

    #[test]
    fn offline_and_configured_ports_without_data() {
        let views = aggregate(
            &[],
            &[sw("edge", "192.0.2.11", Some(vec![2, 1]))],
            &HashMap::new(),
            50,
        );
        assert_eq!(views.len(), 1);
        assert!(!views[0].online);
        let indexes: Vec<u32> = views[0].ports.iter().map(|p| p.ifindex).collect();
        assert_eq!(indexes, vec![1, 2]);
        assert!(views[0].ports[0].oper_status.is_none());
        assert_eq!(views[0].ports[0].flaps, Some(0));
    }

    #[test]
    fn unconfigured_switch_is_not_hidden() {
        let all = vec![(
            "switch:192.0.2.99|switch.port.oper_status|ifindex=7,name=0/7".to_string(),
            1.0,
        )];
        let views = aggregate(&all, &[], &HashMap::new(), 0);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].name, "192.0.2.99");
        assert_eq!(views[0].ports[0].ifindex, 7);
    }
}
