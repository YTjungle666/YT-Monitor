//! IF-MIB column OIDs and the small pure helpers around them.
//!
//! Kept apart from the polling worker so the arithmetic (rates, port
//! selection, address normalisation) can be tested without a network.

use snmpify::usm::AuthProtocol;
use snmpify::Value;
use std::net::SocketAddr;

pub const IF_DESCR: &[u32] = &[1, 3, 6, 1, 2, 1, 2, 2, 1, 2];
pub const IF_OPER_STATUS: &[u32] = &[1, 3, 6, 1, 2, 1, 2, 2, 1, 8];
pub const IF_LAST_CHANGE: &[u32] = &[1, 3, 6, 1, 2, 1, 2, 2, 1, 9];
pub const IF_IN_DISCARDS: &[u32] = &[1, 3, 6, 1, 2, 1, 2, 2, 1, 13];
pub const IF_IN_ERRORS: &[u32] = &[1, 3, 6, 1, 2, 1, 2, 2, 1, 14];
pub const IF_OUT_DISCARDS: &[u32] = &[1, 3, 6, 1, 2, 1, 2, 2, 1, 19];
pub const IF_OUT_ERRORS: &[u32] = &[1, 3, 6, 1, 2, 1, 2, 2, 1, 20];
pub const IF_HC_IN_OCTETS: &[u32] = &[1, 3, 6, 1, 2, 1, 31, 1, 1, 1, 6];
pub const IF_HC_OUT_OCTETS: &[u32] = &[1, 3, 6, 1, 2, 1, 31, 1, 1, 1, 10];
pub const IF_HIGH_SPEED: &[u32] = &[1, 3, 6, 1, 2, 1, 31, 1, 1, 1, 15];

pub const M_UP: &str = "switch.up";
pub const M_OPER_STATUS: &str = "switch.port.oper_status";
pub const M_SPEED: &str = "switch.port.speed_mbps";
pub const M_RX_BPS: &str = "switch.port.rx_bps";
pub const M_TX_BPS: &str = "switch.port.tx_bps";
pub const M_IN_ERRORS: &str = "switch.port.in_errors";
pub const M_OUT_ERRORS: &str = "switch.port.out_errors";
pub const M_IN_DISCARDS: &str = "switch.port.in_discards";
pub const M_OUT_DISCARDS: &str = "switch.port.out_discards";
pub const M_LAST_CHANGE: &str = "switch.port.last_change";
pub const M_FLAPS: &str = "switch.port.flaps";

/// `switch:<ip>` series host for a configured `addr`.
pub fn host_id(addr: &str) -> String {
    let ip = if let Ok(sa) = addr.parse::<SocketAddr>() {
        sa.ip().to_string()
    } else if let Some(rest) = addr.strip_prefix('[') {
        rest.split(']').next().unwrap_or(addr).to_string()
    } else if addr.matches(':').count() == 1 {
        match addr.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() => h.to_string(),
            _ => addr.to_string(),
        }
    } else {
        addr.to_string()
    };
    format!("switch:{ip}")
}

/// `Client::connect` does not imply port 161, so add it when absent.
pub fn target_addr(addr: &str) -> String {
    let has_port = addr.matches(':').count() == 1
        && addr
            .rsplit_once(':')
            .is_some_and(|(_, p)| p.parse::<u16>().is_ok());
    if addr.parse::<SocketAddr>().is_ok() || has_port {
        addr.to_string()
    } else if addr.contains(':') {
        format!("[{}]:161", addr.trim_matches(['[', ']']))
    } else {
        format!("{addr}:161")
    }
}

pub fn auth_protocol(name: &str) -> Option<AuthProtocol> {
    match name.to_ascii_lowercase().as_str() {
        "md5" | "hmac-md5" => Some(AuthProtocol::Md5),
        "sha1" | "sha" | "hmac-sha1" => Some(AuthProtocol::Sha1),
        "sha256" | "hmac-sha256" => Some(AuthProtocol::Sha256),
        _ => None,
    }
}

pub fn as_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Integer(i) => u64::try_from(*i).ok(),
        Value::Counter32(x) | Value::Gauge32(x) | Value::TimeTicks(x) => Some(u64::from(*x)),
        Value::Counter64(x) => Some(*x),
        _ => None,
    }
}

pub fn as_text(v: &Value) -> Option<String> {
    match v {
        Value::OctetString(b) => {
            let s = String::from_utf8_lossy(b).trim().to_string();
            (!s.is_empty()).then_some(s)
        }
        _ => None,
    }
}

/// Bits per second between two counter readings. A backwards step means the
/// counter reset (switch reboot); returning `None` skips that one sample
/// instead of writing a nonsense spike.
pub fn rate_bps(prev: Option<u64>, cur: u64, elapsed_secs: f64) -> Option<f64> {
    let prev = prev?;
    if elapsed_secs <= 0.0 || cur < prev {
        return None;
    }
    Some((cur - prev) as f64 * 8.0 / elapsed_secs)
}

fn first_number(s: &str) -> Option<u32> {
    let digits: String = s
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn last_number(s: &str) -> Option<u32> {
    let mut best = None;
    let mut run = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            run.push(c);
        } else if !run.is_empty() {
            best = run.parse().ok().or(best);
            run.clear();
        }
    }
    if !run.is_empty() {
        best = run.parse().ok().or(best);
    }
    best
}

/// Slot/port from a physical ifDescr such as `0/15`, `GigabitEthernet0/15`,
/// `Slot 0 Port 15` or `Slot: 0 Port: 15 10G - Level`.
pub fn parse_slot_port(descr: &str) -> Option<(u32, u32)> {
    let lower = descr.to_ascii_lowercase();
    if !descr.contains('/') && !lower.contains("slot") && !lower.contains("port") {
        return None;
    }
    let port = |marker: usize| first_number(&descr[marker + 4..]);
    if let Some(slot_pos) = marker(&lower, "slot") {
        let slot = first_number(&descr[slot_pos + 4..])?;
        let port = port_marker(&lower)
            .and_then(port)
            .or_else(|| descr.rfind('/').and_then(|p| first_number(&descr[p + 1..])))
            .or_else(|| last_number(descr))?;
        return Some((slot, port));
    }
    // No explicit slot marker: a bare `Port 15` is slot 0; otherwise use the
    // first number of the existing slash form (`GigabitEthernet1/0/15`).
    if let Some(port_pos) = port_marker(&lower) {
        return Some((0, port(port_pos)?));
    }
    let slot = first_number(descr)?;
    let port = first_number(&descr[descr.rfind('/')? + 1..])?;
    Some((slot, port))
}

/// Find an independent `word` token (not part of a vendor name).
fn marker(lower: &str, word: &str) -> Option<usize> {
    for (pos, _) in lower.match_indices(word) {
        let before = lower[..pos].chars().next_back();
        let after = lower[pos + word.len()..].chars().next();
        let before_ok = before.is_none_or(|c| !c.is_ascii_alphanumeric());
        let after_ok = after.is_none_or(|c| c == ':' || c == '/' || c.is_ascii_whitespace());
        if before_ok && after_ok {
            return Some(pos);
        }
    }
    None
}

fn port_marker(lower: &str) -> Option<usize> {
    marker(lower, "port")
}

/// Compact display label (`0/15`) when the ifDescr has a slot/port pair.
pub fn port_label(descr: &str, ifindex: u32) -> String {
    if descr.is_empty() {
        return ifindex.to_string();
    }
    match parse_slot_port(descr) {
        Some((slot, port)) => format!("{slot}/{port}"),
        None => descr.to_string(),
    }
}

/// Ports to poll: the explicit list, else physical ports whose ifDescr says
/// slot 0, else the 1..=16 fallback for switches with anonymous interfaces.
pub fn select_ports(cfg: Option<&[u32]>, descriptions: &[(u32, String)]) -> Vec<u32> {
    if let Some(list) = cfg {
        let mut out = list.to_vec();
        out.sort_unstable();
        out.dedup();
        return out;
    }
    let mut slot0: Vec<u32> = descriptions
        .iter()
        .filter(|(_, d)| parse_slot_port(d).is_some_and(|(slot, _)| slot == 0))
        .map(|(idx, _)| *idx)
        .collect();
    if slot0.is_empty() {
        return (1..=16).collect();
    }
    slot0.sort_unstable();
    slot0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_skips_counter_rollback_and_first_poll() {
        assert_eq!(rate_bps(None, 100, 60.0), None);
        assert_eq!(rate_bps(Some(100), 90, 60.0), None);
        assert_eq!(rate_bps(Some(100), 100, 60.0), Some(0.0));
        assert_eq!(rate_bps(Some(1_000), 4_000, 3.0), Some(8_000.0));
        assert_eq!(rate_bps(Some(1_000), 4_000, 0.0), None);
    }

    #[test]
    fn slot_port_formats() {
        assert_eq!(parse_slot_port("0/15"), Some((0, 15)));
        assert_eq!(parse_slot_port("GigabitEthernet0/15"), Some((0, 15)));
        assert_eq!(parse_slot_port("Slot 0 Port 15"), Some((0, 15)));
        assert_eq!(
            parse_slot_port("Slot: 0 Port: 15 10G - Level"),
            Some((0, 15))
        );
        assert_eq!(parse_slot_port("3Com Port 15"), Some((0, 15)));
        assert_eq!(parse_slot_port("GigabitEthernet1/0/15"), Some((1, 15)));
        assert_eq!(
            parse_slot_port("SomePortAdapter1/0/15"),
            Some((1, 15)),
            "a vendor name containing 'port' is not a port marker"
        );
        assert_eq!(parse_slot_port("lo"), None);
        assert_eq!(port_label("Vlan10", 10), "Vlan10");
    }

    #[test]
    fn select_ports_prefers_slot_zero_then_fallback() {
        let descrs = vec![
            (1, "0/1".to_string()),
            (2, "0/2".to_string()),
            (9, "1/1".to_string()),
            (10, "lo".to_string()),
        ];
        assert_eq!(select_ports(None, &descrs), vec![1, 2]);
        assert_eq!(
            select_ports(Some(&[9, 1, 9]), &descrs),
            vec![1, 9],
            "explicit list is sorted and deduplicated"
        );
        let anonymous = vec![(1, "eth0".to_string()), (2, "eth1".to_string())];
        assert_eq!(select_ports(None, &anonymous), (1..=16).collect::<Vec<_>>());
    }

    #[test]
    fn host_and_target_normalisation() {
        assert_eq!(host_id("192.0.2.10"), "switch:192.0.2.10");
        assert_eq!(host_id("192.0.2.10:1161"), "switch:192.0.2.10");
        assert_eq!(host_id("[2001:db8::1]:161"), "switch:2001:db8::1");
        assert_eq!(target_addr("192.0.2.10"), "192.0.2.10:161");
        assert_eq!(target_addr("192.0.2.10:1161"), "192.0.2.10:1161");
        assert_eq!(target_addr("2001:db8::1"), "[2001:db8::1]:161");
    }

    #[test]
    fn auth_protocol_names() {
        assert_eq!(auth_protocol("md5"), Some(AuthProtocol::Md5));
        assert_eq!(auth_protocol("sha1"), Some(AuthProtocol::Sha1));
        assert_eq!(auth_protocol("SHA256"), Some(AuthProtocol::Sha256));
        assert_eq!(auth_protocol("sha512"), None);
    }
}
