//! ytmon-server — assembly only: load config, open the store, start workers,
//! serve HTTP. Every behaviour lives in its own module.
//!
//!   config.rs  /etc/ytmon/server.toml
//!   state.rs   shared handler state
//!   api.rs     HTTP routes + handlers
//!   web.rs     the single HTML page
//!   store.rs   redb schema, ingest, queries
//!   probe.rs   ICMP / TCP / HTTP active probes
//!   pve.rs     read-only PVE discovery
//!   alert/     rules, state machine, Telegram delivery
//!   snmp.rs    SNMPv3 switch polling
//!   trap.rs    SNMPv3 linkUp/linkDown receiver

mod alert;
mod api;
mod config;
mod db_cache;
mod probe;
mod pve;
mod report;
mod retention;
mod snmp;
mod snmp_mib;
mod state;
mod store;
mod switch_view;
mod trap;
mod web;

use clap::Parser;
use std::sync::Arc;
use tokio::sync::RwLock;

use config::FileCfg;
use state::App;
use store::Store;

#[derive(Parser, Debug)]
#[command(name = "ytmon-server", version, about = "ytmon ingest + query server")]
struct Args {
    /// Path to server.toml (missing file = defaults, discovery/probes off)
    #[arg(long, default_value = "/etc/ytmon/server.toml")]
    config: String,
    /// Overridden by `listen` in the config file
    #[arg(long, default_value = "0.0.0.0:9180")]
    listen: String,
    /// Overridden by `db` in the config file
    #[arg(long, default_value = "/var/lib/ytmon/ytmon.db")]
    db: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use tracing_subscriber::EnvFilter;
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let args = Args::parse();
    let cfg = Arc::new(FileCfg::load(&args.config)?);

    let listen = cfg.listen_or(&args.listen);
    let db_path = cfg.db_or(&args.db);
    if let Some(dir) = std::path::Path::new(&db_path).parent() {
        std::fs::create_dir_all(dir)?;
    }

    let db_cache_mb = cfg.db_cache_mb();
    let store = Store::open_with_cache(&db_path, db_cache_mb)?;
    tracing::info!(
        db = %db_path,
        cache_mb = db_cache_mb,
        series = store.series_count()?,
        "store opened"
    );

    let pve_guests: Arc<RwLock<Vec<pve::Guest>>> = Arc::new(RwLock::new(Vec::new()));

    let pve_on = if let Some(pcfg) = cfg.pve_cfg() {
        tracing::info!(node = %pcfg.node, base = %pcfg.base, "pve discovery enabled");
        tokio::spawn(pve::run(store.clone(), pcfg, pve_guests.clone()));
        true
    } else {
        false
    };

    if !cfg.probes.is_empty() {
        tracing::info!(count = cfg.probes.len(), "probes enabled");
        tokio::spawn(probe::run(
            store.clone(),
            cfg.probes.clone(),
            cfg.probe_interval(),
            pve_guests.clone(),
            pve_on,
        ));
    }

    let port_names = snmp::new_port_names();
    if !cfg.switches.is_empty() {
        tracing::info!(count = cfg.switches.len(), "snmp switch polling enabled");
        tokio::spawn(snmp::run(
            store.clone(),
            cfg.switches.clone(),
            port_names.clone(),
        ));
    }
    if let Some(trap_cfg) = &cfg.snmp_trap {
        if let Some(user) = cfg.trap_user() {
            // The switch's trap target may reuse the polling user's password;
            // if the trap section omits it, fall back to the first switch.
            let auth_password_file = trap_cfg.auth_password_file.clone().or_else(|| {
                cfg.switches
                    .first()
                    .and_then(|s| s.auth_password_file.clone())
            });
            tracing::info!(bind = %trap_cfg.bind, user = %user, "snmp trap receiver enabled");
            tokio::spawn(trap::run(
                store.clone(),
                trap_cfg.bind.clone(),
                user,
                trap_cfg.auth_protocol.clone(),
                auth_password_file,
                port_names.clone(),
            ));
        } else {
            tracing::warn!(
                "snmp_trap configured but no user (and no first switch); trap receiver disabled"
            );
        }
    }

    if let Some(acfg) = cfg.alert_cfg() {
        tracing::info!(
            rules = %acfg.rules_file,
            interval = acfg.interval_secs,
            "alerting enabled"
        );
        tokio::spawn(alert::run(store.clone(), acfg));
    }

    if let Some(rcfg) = cfg.retention_cfg() {
        tracing::info!(
            interval = rcfg.interval_secs,
            dry_run = rcfg.prune_dry_run,
            "retention worker enabled"
        );
        tokio::spawn(retention::run(store.clone(), rcfg));
    }

    if let Some((tg, rcfg)) = cfg.monthly_report() {
        tracing::info!(
            hour = rcfg.hour,
            source = if rcfg.pve.is_some() { "pve-rrd" } else { "agent" },
            exclude = ?rcfg.exclude,
            "monthly traffic report enabled"
        );
        tokio::spawn(report::run(store.clone(), tg, rcfg, pve_guests.clone()));
    }

    // One-time identity migration: series were keyed by host name, so a rename
    // used to strand the history under the old name. Rewrite them onto node ids
    // (ct:1044, vm:1144, host:pve) before anything starts writing again.
    let agents = cfg.agents.clone().unwrap_or_default();
    if !pve_on && agents.iter().any(|a| a.node_id.is_none()) {
        tracing::warn!(
            agents = agents.iter().filter(|a| a.node_id.is_none()).count(),
            "agents without node_id need PVE discovery; configure pve_token_file or pin node_id"
        );
    }
    if store.get_meta("identity:v2")?.is_none() {
        let complete = agents.iter().all(|a| a.node_id.is_some());
        // A fresh store has no host-name series to migrate, so recording the
        // marker is safe. An existing store with auto-identity agents is not:
        // their old rows would be stranded, and setting the marker would make
        // that permanent. Ask for one explicit node_id instead.
        if complete || store.hosts()?.is_empty() {
            let map: std::collections::HashMap<String, String> = agents
                .iter()
                .filter_map(|a| a.node_id.clone().map(|id| (a.name.clone(), id)))
                .collect();
            match store.migrate_identity(&map) {
                Ok(n) => {
                    tracing::info!(series = n, "identity migration: host names -> node ids");
                    store.set_meta("identity:v2", "1")?;
                }
                Err(e) => tracing::error!(error = %e, "identity migration failed, will retry"),
            }
        } else {
            tracing::warn!(
                agents = agents.iter().filter(|a| a.node_id.is_none()).count(),
                "identity migration skipped: agents without node_id; set node_id once to migrate old host-name series"
            );
        }
    }

    let state = App {
        store,
        pve_guests,
        cfg: cfg.clone(),
        tokens: App::token_book(&agents),
    };
    // Two routers from one state: the ingest API (no page, no credentials) and
    // the dashboard (Basic auth). Keeping them separate means `GET /` on the
    // agent port is a 404, not an unauthenticated page.
    let ingest = api::ingest_router(state.clone());
    let panel = api::panel_router(state);

    // An optional second listener serves the dashboard, so it can sit on :80
    // while agents keep posting to the original port — changing the ingest URL
    // would mean touching every agent config, including the hypervisor's.
    if let Some(extra) = &cfg.extra_listen {
        let addr: std::net::SocketAddr = extra.parse()?;
        let second = tokio::net::TcpListener::bind(addr).await?;
        tracing::info!(%addr, "dashboard listening");
        tokio::spawn(async move {
            if let Err(e) = axum::serve(second, panel).await {
                tracing::error!(error = %e, "dashboard listener stopped");
            }
        });
    }

    let addr: std::net::SocketAddr = listen.parse()?;
    tracing::info!(%addr, "ingest listening");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, ingest).await?;
    Ok(())
}
