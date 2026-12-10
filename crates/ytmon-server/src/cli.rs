//! Command-line surface. Kept out of `main.rs` so the default path — no
//! subcommand, start the server — stays obvious, and so the parse rules that
//! guarantee backward compatibility have tests.

use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(name = "ytmon-server", version, about = "ytmon ingest + query server")]
pub(crate) struct Args {
    /// Optional subcommand. Without one this binary serves, exactly as before.
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Path to server.toml (missing file = defaults, discovery/probes off)
    ///
    /// Global so `ytmon-server compact` reads the same file: the cache budget
    /// and the database path must come from one place, not two defaults.
    #[arg(long, global = true, default_value = "/etc/ytmon/server.toml")]
    pub config: String,

    /// Overridden by `listen` in the config file
    #[arg(long, default_value = "0.0.0.0:9180")]
    pub listen: String,

    /// Overridden by `db` in the config file
    #[arg(long, global = true, default_value = "/var/lib/ytmon/ytmon.db")]
    pub db: String,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    /// Reclaim free pages in an existing database file (offline, manual only)
    Compact,
}

#[cfg(test)]
mod tests {
    use super::*;

    // The flags existed before any subcommand did; adding one must not change
    // what a bare invocation does.
    #[test]
    fn no_subcommand_parses_the_serving_flags() {
        let args = Args::try_parse_from([
            "ytmon-server",
            "--config",
            "/etc/ytmon/server.toml",
            "--listen",
            "0.0.0.0:9180",
            "--db",
            "/var/lib/ytmon/ytmon.db",
        ])
        .unwrap();
        assert_eq!(args.command, None);
        assert_eq!(args.listen, "0.0.0.0:9180");
        assert_eq!(args.db, "/var/lib/ytmon/ytmon.db");
    }

    #[test]
    fn bare_invocation_keeps_the_old_defaults() {
        let args = Args::try_parse_from(["ytmon-server"]).unwrap();
        assert_eq!(args.command, None);
        assert_eq!(args.config, "/etc/ytmon/server.toml");
        assert_eq!(args.db, "/var/lib/ytmon/ytmon.db");
    }

    #[test]
    fn compact_takes_the_db_path_after_the_subcommand() {
        let args =
            Args::try_parse_from(["ytmon-server", "compact", "--db", "/tmp/ytmon.db"]).unwrap();
        assert_eq!(args.command, Some(Command::Compact));
        assert_eq!(args.db, "/tmp/ytmon.db");
    }

    // `--config` and `--db` are global, so the operator can put them on either
    // side of the subcommand instead of guessing.
    #[test]
    fn compact_also_inherits_shared_flags_given_before_it() {
        let args = Args::try_parse_from([
            "ytmon-server",
            "--config",
            "/etc/ytmon/server.toml",
            "--db",
            "/tmp/ytmon.db",
            "compact",
        ])
        .unwrap();
        assert_eq!(args.command, Some(Command::Compact));
        assert_eq!(args.config, "/etc/ytmon/server.toml");
        assert_eq!(args.db, "/tmp/ytmon.db");
    }
}
