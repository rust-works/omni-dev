//! Datadog CLI stub pointing to `pup`.
//!
//! All Datadog functionality has been removed from omni-dev in favour of
//! Datadog's official CLI, [pup](https://github.com/DataDog/pup) (#2300).
//! The removed subcommands stay behind as hidden stubs that accept any
//! arguments or flags and exit non-zero with a pointer to `pup`.

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

/// Short one-line summary for `omni-dev --help` and `-h`.
pub const REMOVED_ABOUT: &str =
    "Datadog functionality has been removed from omni-dev. Use pup instead: \
     https://github.com/DataDog/pup";

/// Full notice printed by `omni-dev datadog`, `omni-dev datadog --help`,
/// and any removed Datadog subcommand.
pub const REMOVED_NOTICE: &str = "\
Datadog functionality has been removed from omni-dev.
Use pup, Datadog's CLI, instead:
https://github.com/DataDog/pup";

/// Datadog functionality has been removed from omni-dev.
#[derive(Parser)]
#[command(about = REMOVED_ABOUT, long_about = REMOVED_NOTICE)]
pub struct DatadogCommand {
    /// The Datadog subcommand to execute.
    #[command(subcommand)]
    pub command: Option<DatadogSubcommands>,
}

/// Arguments of a removed Datadog subcommand.
///
/// Accepts and ignores every argument or flag (including `--help`) so every
/// historical invocation prints [`REMOVED_NOTICE`] and exits non-zero instead
/// of clap's "unrecognized subcommand".
#[derive(Parser)]
#[command(
    disable_help_flag = true,
    disable_help_subcommand = true,
    ignore_errors = true
)]
pub struct RemovedSubcommand {
    /// Ignored; the subcommand has been removed in favour of `pup`.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        num_args = 0..,
        hide = true
    )]
    args: Vec<String>,
}

impl RemovedSubcommand {
    /// Always fails with [`REMOVED_NOTICE`].
    fn execute(self) -> Result<()> {
        bail!("{REMOVED_NOTICE}");
    }
}

/// Removed Datadog subcommands.
#[derive(Subcommand)]
pub enum DatadogSubcommands {
    /// Removed in favour of `pup`.
    #[command(hide = true, about = REMOVED_ABOUT, long_about = REMOVED_NOTICE)]
    Auth(RemovedSubcommand),
    /// Removed in favour of `pup`.
    #[command(hide = true, about = REMOVED_ABOUT, long_about = REMOVED_NOTICE)]
    Dashboard(RemovedSubcommand),
    /// Removed in favour of `pup`.
    #[command(hide = true, about = REMOVED_ABOUT, long_about = REMOVED_NOTICE)]
    Downtime(RemovedSubcommand),
    /// Removed in favour of `pup`.
    #[command(hide = true, about = REMOVED_ABOUT, long_about = REMOVED_NOTICE)]
    Events(RemovedSubcommand),
    /// Removed in favour of `pup`.
    #[command(hide = true, about = REMOVED_ABOUT, long_about = REMOVED_NOTICE)]
    Hosts(RemovedSubcommand),
    /// Removed in favour of `pup`.
    #[command(hide = true, about = REMOVED_ABOUT, long_about = REMOVED_NOTICE)]
    Logs(RemovedSubcommand),
    /// Removed in favour of `pup`.
    #[command(hide = true, about = REMOVED_ABOUT, long_about = REMOVED_NOTICE)]
    Metrics(RemovedSubcommand),
    /// Removed in favour of `pup`.
    #[command(hide = true, about = REMOVED_ABOUT, long_about = REMOVED_NOTICE)]
    Monitor(RemovedSubcommand),
    /// Removed in favour of `pup`.
    #[command(hide = true, about = REMOVED_ABOUT, long_about = REMOVED_NOTICE)]
    Slo(RemovedSubcommand),
}

impl DatadogCommand {
    /// Executes the Datadog command.
    pub fn execute(self) -> Result<()> {
        match self.command {
            None => {
                println!("{REMOVED_NOTICE}");
                Ok(())
            }
            Some(
                DatadogSubcommands::Auth(cmd)
                | DatadogSubcommands::Dashboard(cmd)
                | DatadogSubcommands::Downtime(cmd)
                | DatadogSubcommands::Events(cmd)
                | DatadogSubcommands::Hosts(cmd)
                | DatadogSubcommands::Logs(cmd)
                | DatadogSubcommands::Metrics(cmd)
                | DatadogSubcommands::Monitor(cmd)
                | DatadogSubcommands::Slo(cmd),
            ) => cmd.execute(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Commands};
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Cli {
        let mut argv = vec!["omni-dev"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv).unwrap()
    }

    #[test]
    fn bare_datadog_prints_removed_notice_and_succeeds() {
        let cli = parse(&["datadog"]);
        match cli.command {
            Commands::Datadog(cmd) => {
                assert!(cmd.command.is_none());
                cmd.execute().unwrap();
            }
            _ => panic!("expected Commands::Datadog"),
        }
    }

    #[test]
    fn help_shows_removed_notice_and_hides_all_removed_subcommands() {
        let mut root = Cli::command();
        let sub = root
            .find_subcommand_mut("datadog")
            .expect("datadog subcommand exists");
        let long_help = sub.render_long_help().to_string();
        assert!(long_help.contains("pup"), "{long_help}");
        assert!(
            long_help.contains("https://github.com/DataDog/pup"),
            "{long_help}"
        );

        for removed in [
            "auth",
            "dashboard",
            "downtime",
            "events",
            "hosts",
            "logs",
            "metrics",
            "monitor",
            "slo",
        ] {
            let hidden = sub
                .find_subcommand_mut(removed)
                .unwrap_or_else(|| panic!("hidden stub `{removed}` must be registered"));
            assert!(hidden.is_hide_set(), "`{removed}` must be hidden from help");
            let hidden_help = hidden.render_long_help().to_string();
            assert!(
                hidden_help.contains("https://github.com/DataDog/pup"),
                "`{removed}` help missing URL: {hidden_help}"
            );
        }
    }

    #[test]
    fn every_removed_subcommand_invocation_fails_with_removed_notice() {
        for args in [
            &["datadog", "auth"][..],
            &["datadog", "auth", "status"][..],
            &["datadog", "auth", "login"][..],
            &["datadog", "auth", "logout"][..],
            &["datadog", "auth", "--help"][..],
            &["datadog", "auth", "-h"][..],
            &["datadog", "dashboard", "list", "--filter-shared"][..],
            &["datadog", "dashboard", "get", "abc-123"][..],
            &["datadog", "downtime", "list", "--active-only"][..],
            &[
                "datadog",
                "events",
                "list",
                "--filter",
                "service:api",
                "--from",
                "1h",
            ][..],
            &["datadog", "hosts", "list", "--filter", "env:prod"][..],
            &[
                "datadog",
                "logs",
                "search",
                "--filter",
                "status:error",
                "--from",
                "15m",
            ][..],
            &[
                "datadog",
                "metrics",
                "query",
                "--query",
                "avg:system.cpu.user{*}",
                "--from",
                "1h",
            ][..],
            &["datadog", "metrics", "catalog", "list", "--host", "web-01"][..],
            &["datadog", "monitor", "list", "--tags", "env:prod"][..],
            &["datadog", "monitor", "get", "12345", "-o", "yaml"][..],
            &["datadog", "monitor", "search", "--query", "status:alert"][..],
            &[
                "datadog",
                "monitor",
                "--profile",
                "nonexistent",
                "list",
                "--tags",
                "env:prod",
            ][..],
            &[
                "--profile",
                "nonexistent",
                "datadog",
                "monitor",
                "list",
                "--tags",
                "env:prod",
            ][..],
            &["datadog", "monitor", "--profile"][..],
            &["datadog", "monitor", "--help"][..],
            &["datadog", "monitor", "-h"][..],
            &["datadog", "slo", "list", "--tags", "team:platform"][..],
            &["datadog", "slo", "get", "abc123"][..],
        ] {
            let cli = parse(args);
            let err = match cli.command {
                Commands::Datadog(cmd) => cmd.execute().unwrap_err(),
                _ => panic!("expected Commands::Datadog for {args:?}"),
            };
            let msg = err.to_string();
            assert_eq!(msg, REMOVED_NOTICE, "unexpected error for {args:?}: {msg}");
        }
    }

    #[tokio::test]
    async fn cli_execute_skips_profile_validation_for_removed_notice() {
        let cli = parse(&["--profile", "definitely-not-a-profile", "datadog"]);
        cli.execute().await.unwrap();

        let cli = parse(&[
            "--profile",
            "definitely-not-a-profile",
            "datadog",
            "monitor",
            "list",
            "--tags",
            "env:prod",
        ]);
        let err = cli.execute().await.unwrap_err();
        assert_eq!(err.to_string(), REMOVED_NOTICE);
    }
}
