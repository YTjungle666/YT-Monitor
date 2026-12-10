//! Alert rules (`rules.toml`).
//!
//! Two kinds, deliberately only two:
//!
//!   threshold — a metric crosses a number (cpu, memory, disk, probe.up, ...)
//!   stale     — a host stopped reporting samples
//!
//! Anything more expressive (rate(), avg_over_time(), multi-condition joins)
//! belongs in a query language we do not have, and every alert that needs it
//! is usually better served by exporting a derived metric from the agent.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Gt,
    Lt,
}

/// Severity, ordered so `Warning < Critical` and comparisons work directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Warning,
    Critical,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Warning => "warning",
            Level::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Threshold,
    Stale,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Rule {
    pub name: String,
    #[serde(default = "kind_threshold")]
    pub kind: Kind,
    /// Metric name for threshold rules, e.g. `cpu.usage_pct`.
    #[serde(default)]
    pub metric: String,
    /// Optional denominator series, same host. When set, the rule compares
    /// `metric / denominator * 100` instead of the raw value — this is how
    /// "memory above 80%" is expressed for containers that have no cgroup
    /// memory limit (`memory.max = max`), where PVE's configured maxmem is
    /// the only meaningful total.
    #[serde(default)]
    pub denominator_metric: Option<String>,
    /// Human title shown in notifications, e.g. "CPU 占用过高".
    #[serde(default)]
    pub title: Option<String>,
    /// `["*"]`, a node id (`ct:1022`), a name (`YT-Board`), or a prefix
    /// wildcard (`YT-*`). Both namespaces work because the caller tests the id
    /// and the display label.
    #[serde(default = "all_hosts")]
    pub hosts: Vec<String>,
    #[serde(default = "op_gt")]
    pub op: Op,
    #[serde(default)]
    pub warning: Option<f64>,
    #[serde(default)]
    pub critical: Option<f64>,
    /// How long the condition must hold before it fires. For `stale` rules
    /// this is the age at which a host counts as gone.
    #[serde(default = "default_for")]
    pub for_secs: u64,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Shown verbatim in notifications (`%`, `MB`, `ms`, ...).
    #[serde(default)]
    pub unit: Option<String>,
}

fn kind_threshold() -> Kind {
    Kind::Threshold
}
fn all_hosts() -> Vec<String> {
    vec!["*".to_string()]
}
fn op_gt() -> Op {
    Op::Gt
}
fn default_for() -> u64 {
    300
}
fn yes() -> bool {
    true
}

impl Rule {
    /// Does this rule apply to `host`?
    pub fn matches_host(&self, host: &str) -> bool {
        self.hosts.iter().any(|p| {
            p == "*"
                || p == host
                || p.strip_suffix('*')
                    .is_some_and(|prefix| host.starts_with(prefix))
        })
    }

    /// Severity for a raw value. `Ok` means the condition is not met.
    pub fn severity(&self, value: f64) -> Level {
        match self.kind {
            Kind::Stale => Level::Ok, // handled by the caller, which knows age
            Kind::Threshold => {
                let hit = |t: Option<f64>| match (self.op, t) {
                    (Op::Gt, Some(t)) => value > t,
                    (Op::Lt, Some(t)) => value < t,
                    _ => false,
                };
                if hit(self.critical) {
                    Level::Critical
                } else if hit(self.warning) {
                    Level::Warning
                } else {
                    Level::Ok
                }
            }
        }
    }

    /// The threshold that produced `level` is intentionally not shown in
    /// notifications: the operator wants "current value", not the rule's
    /// internals.
    pub fn _threshold_of(&self, level: Level) -> Option<f64> {
        match level {
            Level::Critical => self.critical,
            Level::Warning => self.warning,
            Level::Ok => None,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct RulesFile {
    #[serde(default)]
    pub rules: Vec<Rule>,
}

impl RulesFile {
    pub fn load(path: &str) -> anyhow::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(toml::from_str(&text)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The checked-in rules file is what operators copy to `/etc/ytmon`; a rule
    /// that exists only in this test would guard nothing.
    fn deploy_rules() -> RulesFile {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../deploy/rules.toml"
        ));
        toml::from_str(text).expect("deploy/rules.toml parses")
    }

    #[test]
    fn ct1166_mem_high_water_guards_anon_growth() {
        let rules = deploy_rules();
        let rule = rules
            .rules
            .iter()
            .find(|r| r.name == "ct1166_mem_high_water")
            .expect("ct1166_mem_high_water exists in deploy/rules.toml");

        assert_eq!(rule.kind, Kind::Threshold);
        assert_eq!(rule.metric, "mem.anon_bytes");
        assert_eq!(rule.denominator_metric.as_deref(), Some("pve.maxmem_bytes"));
        assert_eq!(rule.op, Op::Gt);
        assert_eq!(rule.warning, Some(85.0));
        assert_eq!(rule.critical, Some(95.0));
        assert_eq!(rule.for_secs, 300);
        assert_eq!(rule.unit.as_deref(), Some("%"));
        assert_eq!(rule.hosts, vec!["ct:1166".to_string()]);
        assert!(rule.enabled);

        // Exactly one guest: the other containers keep the generic mem_high.
        assert!(rule.matches_host("ct:1166"));
        assert!(!rule.matches_host("ct:1167"));
    }
}
