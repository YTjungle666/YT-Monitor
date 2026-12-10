//! Server configuration (`/etc/ytmon/server.toml`).
//!
//! Every field is optional: a missing file yields a server that only ingests
//! and serves, with discovery and probes disabled. That keeps "empty config"
//! a valid, safe state rather than a startup failure.

use crate::db_cache::effective_mb;
use crate::probe::ProbeCfg;
use crate::pve;
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Deserialize)]
pub struct AgentToken {
    /// Optional pin. When omitted, ingest resolves the guest from the PVE
    /// discovery cache (reported ctid first, then the configured `name`).
    /// `host:pve` has no guest to resolve, so it must set this.
    pub node_id: Option<String>,
    /// Human label and the join key against the PVE guest list.
    pub name: String,
    pub token: String,
}

fn default_auth_protocol() -> String {
    "sha1".to_string()
}

fn default_switch_interval() -> u64 {
    60
}

fn default_switch_timeout() -> u64 {
    3
}

fn default_trap_bind() -> String {
    "0.0.0.0:162".to_string()
}

/// One SNMPv3 switch to poll (`[[switch]]`).
#[derive(Debug, Clone, Deserialize)]
pub struct SwitchCfg {
    /// Human label used by the dashboard card.
    pub name: String,
    /// `host` or `host:port` (default port 161).
    pub addr: String,
    /// SNMPv3 user name (`usmUser`).
    pub user: String,
    /// `md5`, `sha1` or `sha256`; defaults to `sha1`.
    #[serde(default = "default_auth_protocol")]
    pub auth_protocol: String,
    /// File with the auth password on one line, mode 600. Omitted means
    /// noAuthNoPriv (an SNMPv3 user without authentication).
    #[serde(default)]
    pub auth_password_file: Option<String>,
    /// Seconds between polls (default 60).
    #[serde(default = "default_switch_interval")]
    pub interval_secs: u64,
    /// Explicit ifIndex list. Omitted means "physical ports in slot 0 derived
    /// from ifDescr", falling back to 1..=16 when no slot/port names exist.
    #[serde(default)]
    pub ports: Option<Vec<u32>>,
    /// Per-request SNMP timeout, seconds (default 3).
    #[serde(default = "default_switch_timeout")]
    pub timeout_secs: u64,
}

/// SNMPv3 trap listener (`[snmp_trap]`).
#[derive(Debug, Clone, Deserialize)]
pub struct SnmpTrapCfg {
    /// UDP bind address (default `0.0.0.0:162`).
    #[serde(default = "default_trap_bind")]
    pub bind: String,
    /// USM user accepted for traps; defaults to the first switch's user.
    #[serde(default)]
    pub user: Option<String>,
    /// Auth protocol for authNoPriv traps (default `sha1`).
    #[serde(default = "default_auth_protocol")]
    pub auth_protocol: String,
    /// File with the auth password. Omitted means noAuthNoPriv, or reuse the
    /// first switch's file when one is configured.
    #[serde(default)]
    pub auth_password_file: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct FileCfg {
    pub listen: Option<String>,
    pub db: Option<String>,
    /// redb page-cache budget in MiB (default 64, clamped to 8..=128).
    pub db_cache_mb: Option<u32>,
    /// e.g. https://pve.example.com:8006
    pub pve_base: Option<String>,
    /// e.g. pve
    pub pve_node: Option<String>,
    pub pve_token_file: Option<String>,
    pub pve_interval_secs: Option<u64>,
    pub probe_interval_secs: Option<u64>,
    /// How often rules are evaluated, seconds (default 30).
    pub alert_interval_secs: Option<u64>,
    /// Alert rules file (default /etc/ytmon/rules.toml).
    pub alert_rules_file: Option<String>,
    /// File holding the bot token, one line, mode 600.
    pub telegram_token_file: Option<String>,
    /// Target chat id (private chat or group).
    pub telegram_chat_id: Option<String>,
    /// Local hour (0-23) on the 1st when the monthly traffic report goes out.
    pub monthly_report_hour: Option<u32>,
    /// Set false to switch the monthly report off without touching Telegram settings.
    pub monthly_report_enabled: Option<bool>,
    /// Hosts omitted from the monthly card. NAS lives here by default: its
    /// traffic is mostly LAN backups and says nothing about internet usage.
    pub report_exclude_hosts: Option<Vec<String>>,
    /// Second bind address for the same router, e.g. "0.0.0.0:80" so the
    /// dashboard is reachable without a port while ingest keeps its own.
    pub extra_listen: Option<String>,
    /// Directory whose `bin/` and `install/` are published at `/update`
    /// (default `/srv/ytmon-dist`). Sharing the dashboard's port means the
    /// update page and the panel are one URL with two paths.
    pub dist_root: Option<String>,
    /// Forget a guest that disappeared from PVE after this many seconds of
    /// confirmed absence (default 600, 0 disables). A guest that is merely
    /// switched off is still in the PVE list and is never pruned.
    pub pve_prune_absent_secs: Option<u64>,
    /// One entry per agent. The token is the identity: a rename only changes
    /// `name`, history and alerts stay attached, and revoking one machine means
    /// removing one entry rather than rotating a fleet-wide secret.
    pub agents: Option<Vec<AgentToken>>,
    /// Forget hosts that have not reported for this many days. 0 (the default)
    /// keeps them forever: a guest that is merely switched off should not lose
    /// its history, and a renamed agent is indistinguishable from one that was
    /// turned off until the operator says how long is long enough.
    pub stale_host_days: Option<i64>,
    /// Run hourly/daily downsampling and retention. Off means raw grows without
    /// bound, so this defaults to on.
    pub retention_enabled: Option<bool>,
    /// Count what would be pruned without deleting it.
    pub retention_dry_run: Option<bool>,
    pub retention_interval_secs: Option<u64>,
    /// Host that measures the household uplink (the hypervisor, running the
    /// agent) and the interface facing the optical modem.
    pub report_uplink_host: Option<String>,
    pub report_uplink_iface: Option<String>,
    /// LAN port on that host, reported as the internal-total line.
    pub report_internal_iface: Option<String>,
    #[serde(default)]
    pub probes: Vec<ProbeCfg>,
    /// One entry per switch. Empty means SNMP polling is off.
    #[serde(rename = "switch", default)]
    pub switches: Vec<SwitchCfg>,
    /// Trap listener. Missing means no UDP socket is opened.
    #[serde(default)]
    pub snmp_trap: Option<SnmpTrapCfg>,
}

impl FileCfg {
    pub fn load(path: &str) -> anyhow::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(toml::from_str(&text)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn listen_or(&self, fallback: &str) -> String {
        self.listen.clone().unwrap_or_else(|| fallback.to_string())
    }

    pub fn db_or(&self, fallback: &str) -> String {
        self.db.clone().unwrap_or_else(|| fallback.to_string())
    }

    pub fn db_cache_mb(&self) -> u32 {
        effective_mb(self.db_cache_mb)
    }

    /// Build the PVE discovery config, or `None` when no token file is set or
    /// the file is empty/unreadable (logged, not fatal: monitoring the guests
    /// is more important than discovering them).
    pub fn pve_cfg(&self) -> Option<pve::Cfg> {
        let path = self.pve_token_file.as_ref()?;
        match pve::load_token(path) {
            Ok(token) if !token.is_empty() => Some(pve::Cfg {
                base: self
                    .pve_base
                    .clone()
                    .unwrap_or_else(|| "https://pve.example.com:8006".to_string()),
                node: self.pve_node.clone().unwrap_or_else(|| "pve".to_string()),
                token,
                interval_secs: self.pve_interval_secs.unwrap_or(300),
                prune_absent_secs: self.pve_prune_absent_secs.unwrap_or(600),
                protected: self
                    .probes
                    .iter()
                    .filter_map(|p| p.node_id.clone())
                    .collect(),
            }),
            Ok(_) => {
                tracing::warn!(path = %path, "pve token file empty, discovery disabled");
                None
            }
            Err(e) => {
                tracing::warn!(path = %path, error = %e, "pve token unreadable, discovery disabled");
                None
            }
        }
    }

    pub fn probe_interval(&self) -> u64 {
        self.probe_interval_secs.unwrap_or(60)
    }

    /// A trap configuration needs a user: either its own or the first
    /// switch's. Without switches and without an explicit user there is no
    /// engine user to authenticate, so the listener stays off.
    pub fn trap_user(&self) -> Option<String> {
        let trap = self.snmp_trap.as_ref()?;
        trap.user
            .clone()
            .or_else(|| self.switches.first().map(|s| s.user.clone()))
    }

    /// Content root for the `/update` page, or `None` to not mount it at all —
    /// a server without published binaries should 404 rather than show an
    /// empty catalog.
    pub fn dist_root_path(&self) -> Option<String> {
        let root = self
            .dist_root
            .clone()
            .unwrap_or_else(|| "/srv/ytmon-dist".to_string());
        std::path::Path::new(&root).is_dir().then_some(root)
    }

    /// The monthly report reuses the alert bot but is a separate worker: it
    /// must keep running even if the rules file is missing.
    pub fn monthly_report(&self) -> Option<(crate::alert::telegram::Telegram, crate::report::Cfg)> {
        if !self.monthly_report_enabled.unwrap_or(true) {
            return None;
        }
        let token_file = self.telegram_token_file.clone()?;
        let chat_id = self.telegram_chat_id.clone()?;
        match crate::alert::telegram::Telegram::from_file(&token_file, &chat_id) {
            Ok(t) => Some((t, self.report_cfg())),
            Err(e) => {
                tracing::warn!(error = %e, "telegram unavailable; monthly report disabled");
                None
            }
        }
    }

    pub fn retention_cfg(&self) -> Option<crate::retention::Cfg> {
        if !self.retention_enabled.unwrap_or(true) {
            return None;
        }
        Some(crate::retention::Cfg {
            interval_secs: self.retention_interval_secs.unwrap_or(900),
            prune_dry_run: self.retention_dry_run.unwrap_or(false),
            stale_host_days: self.stale_host_days.unwrap_or(0),
        })
    }

    /// `node_id -> human name`, from the token table and the probe list.
    ///
    /// Series keys and alert state stay on the stable identity (`ct:1022`), but
    /// every card a person reads addresses the machine by its name
    /// (`YT-Board`). A name the agent reports itself lives in the store and
    /// takes precedence over this: the agent knows its own hostname, the config
    /// only knows what the machine was called when it was enrolled.
    pub fn label_map(&self) -> HashMap<String, String> {
        let mut m = HashMap::new();
        for a in self.agents.iter().flatten() {
            if let Some(id) = &a.node_id {
                m.insert(id.clone(), a.name.clone());
            }
        }
        for p in &self.probes {
            if let Some(id) = &p.node_id {
                m.insert(id.clone(), p.name.clone());
            }
        }
        m
    }

    /// Report settings, usable without Telegram (preview/back-fill endpoints).
    pub fn report_cfg(&self) -> crate::report::Cfg {
        crate::report::Cfg {
            hour: self.monthly_report_hour.unwrap_or(9),
            exclude: self.report_exclude_hosts.clone().unwrap_or_default(),
            pve: self.pve_cfg(),
            uplink_host: self.report_uplink_host.clone(),
            uplink_iface: self
                .report_uplink_iface
                .clone()
                .unwrap_or_else(|| "wan".to_string()),
            internal_iface: self
                .report_internal_iface
                .clone()
                .unwrap_or_else(|| "lan".to_string()),
            labels: self.label_map(),
        }
    }

    /// Alerts need a bot token and a chat id; either missing means the
    /// evaluator is not started at all, so an unconfigured server is silent
    /// rather than logging a warning every 30 seconds.
    pub fn alert_cfg(&self) -> Option<crate::alert::Cfg> {
        let token_file = self.telegram_token_file.clone()?;
        let chat_id = self.telegram_chat_id.clone()?;
        if !std::path::Path::new(&token_file).exists() {
            tracing::warn!(path = %token_file, "telegram token file missing, alerts disabled");
            return None;
        }
        Some(crate::alert::Cfg {
            interval_secs: self.alert_interval_secs.unwrap_or(30),
            rules_file: self
                .alert_rules_file
                .clone()
                .unwrap_or_else(|| "/etc/ytmon/rules.toml".to_string()),
            token_file,
            chat_id,
            labels: self.label_map(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_cache_reads_configured_value() {
        let cfg: FileCfg = toml::from_str("db_cache_mb = 96").expect("parse db cache");
        assert_eq!(cfg.db_cache_mb(), 96);
    }

    #[test]
    fn switch_defaults_and_multiple_entries() {
        let cfg: FileCfg = toml::from_str(
            r#"
            [[switch]]
            name = "core"
            addr = "192.0.2.10"
            user = "monitor"

            [[switch]]
            name = "edge"
            addr = "192.0.2.11:1161"
            user = "monitor"
            auth_protocol = "sha256"
            interval_secs = 30
            ports = [1, 2, 24]
            "#,
        )
        .expect("parse switches");

        assert_eq!(cfg.switches.len(), 2);
        let first = &cfg.switches[0];
        assert_eq!(first.auth_protocol, "sha1");
        assert_eq!(first.interval_secs, 60);
        assert_eq!(first.timeout_secs, 3);
        assert!(first.auth_password_file.is_none());
        assert!(first.ports.is_none());

        let second = &cfg.switches[1];
        assert_eq!(second.auth_protocol, "sha256");
        assert_eq!(second.interval_secs, 30);
        assert_eq!(second.ports.as_deref(), Some(&[1, 2, 24][..]));
    }

    #[test]
    fn trap_defaults_to_first_switch_user() {
        let cfg: FileCfg = toml::from_str(
            r#"
            [[switch]]
            name = "core"
            addr = "192.0.2.10"
            user = "monitor"

            [snmp_trap]
            "#,
        )
        .expect("parse trap");

        let trap = cfg.snmp_trap.as_ref().expect("trap section");
        assert_eq!(trap.bind, "0.0.0.0:162");
        assert_eq!(cfg.trap_user().as_deref(), Some("monitor"));
    }

    #[test]
    fn missing_snmp_sections_disable_everything() {
        let cfg: FileCfg = toml::from_str("").expect("empty config");
        assert!(cfg.switches.is_empty());
        assert!(cfg.snmp_trap.is_none());
        assert!(cfg.trap_user().is_none());
    }
}
