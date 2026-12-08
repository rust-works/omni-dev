//! Atlassian CLI stub and configuration migration to jiraiya.
//!
//! All Jira, Confluence, JFM conversion, and Atlassian authentication
//! functionality moved to [jiraiya](https://github.com/rust-works/jiraiya)
//! (#2298). Only `omni-dev atlassian migrate secrets` remains functional; the
//! removed subcommands stay behind as hidden stubs that accept any arguments
//! or flags and exit non-zero with a pointer to jiraiya.

pub(crate) mod migrate;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

/// Short one-line summary for `omni-dev --help` and `-h`.
pub const MOVED_ABOUT: &str =
    "All Atlassian (Jira and Confluence) functionality has moved to jiraiya: \
     https://github.com/rust-works/jiraiya";

/// Full notice printed by `omni-dev atlassian`, `omni-dev atlassian --help`,
/// and any removed Atlassian subcommand.
pub const MOVED_NOTICE: &str = "\
All Atlassian (Jira and Confluence) functionality has moved to jiraiya:
https://github.com/rust-works/jiraiya

To copy your connection settings across, run:
  omni-dev atlassian migrate secrets";

/// Atlassian functionality has moved to jiraiya.
#[derive(Parser)]
#[command(about = MOVED_ABOUT, long_about = MOVED_NOTICE)]
pub struct AtlassianCommand {
    /// The Atlassian subcommand to execute.
    #[command(subcommand)]
    pub command: Option<AtlassianSubcommands>,
}

/// Arguments of a removed Atlassian subcommand.
///
/// Accepts and ignores every argument or flag (including `--help`) so every
/// historical invocation prints [`MOVED_NOTICE`] and exits non-zero instead of
/// clap's "unrecognized subcommand".
#[derive(Parser)]
#[command(
    disable_help_flag = true,
    disable_help_subcommand = true,
    ignore_errors = true
)]
pub struct MovedSubcommand {
    /// Ignored; the subcommand has moved to jiraiya.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        num_args = 0..,
        hide = true
    )]
    args: Vec<String>,
}

impl MovedSubcommand {
    /// Always fails with [`MOVED_NOTICE`].
    fn execute(self) -> Result<()> {
        bail!("{MOVED_NOTICE}");
    }
}

/// Atlassian subcommands.
#[derive(Subcommand)]
pub enum AtlassianSubcommands {
    /// Copies Atlassian configuration to jiraiya, which was extracted from omni-dev.
    Migrate(migrate::MigrateCommand),
    /// Moved to jiraiya.
    #[command(hide = true, about = MOVED_ABOUT, long_about = MOVED_NOTICE)]
    Jira(MovedSubcommand),
    /// Moved to jiraiya.
    #[command(hide = true, about = MOVED_ABOUT, long_about = MOVED_NOTICE)]
    Confluence(MovedSubcommand),
    /// Moved to jiraiya.
    #[command(hide = true, about = MOVED_ABOUT, long_about = MOVED_NOTICE)]
    Convert(MovedSubcommand),
    /// Moved to jiraiya.
    #[command(hide = true, about = MOVED_ABOUT, long_about = MOVED_NOTICE)]
    Auth(MovedSubcommand),
}

impl AtlassianCommand {
    /// Whether this invocation prints the moved notice rather than running
    /// `migrate`, so profile validation does not shadow the notice.
    pub fn is_moved_notice(&self) -> bool {
        !matches!(self.command, Some(AtlassianSubcommands::Migrate(_)))
    }

    /// Executes the Atlassian command.
    pub fn execute(self) -> Result<()> {
        match self.command {
            None => {
                println!("{MOVED_NOTICE}");
                Ok(())
            }
            Some(AtlassianSubcommands::Migrate(cmd)) => cmd.execute(), // patchcov: coverage ignore-line reason="process-bound: reads and writes the real user's settings files and stdin; SecretsCommand::run is the tested seam"
            Some(
                AtlassianSubcommands::Jira(cmd)
                | AtlassianSubcommands::Confluence(cmd)
                | AtlassianSubcommands::Convert(cmd)
                | AtlassianSubcommands::Auth(cmd),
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
    fn bare_atlassian_prints_moved_notice_and_succeeds() {
        let cli = parse(&["atlassian"]);
        match cli.command {
            Commands::Atlassian(cmd) => {
                assert!(cmd.command.is_none());
                assert!(cmd.is_moved_notice());
                cmd.execute().unwrap();
            }
            _ => panic!("expected Commands::Atlassian"),
        }
    }

    #[test]
    fn migrate_is_not_a_moved_notice() {
        let cli = parse(&["atlassian", "migrate", "secrets"]);
        match cli.command {
            Commands::Atlassian(cmd) => assert!(!cmd.is_moved_notice()),
            _ => panic!("expected Commands::Atlassian"),
        }
    }

    #[test]
    fn help_shows_moved_notice_and_only_migrate_subcommand() {
        let mut root = Cli::command();
        let sub = root
            .find_subcommand_mut("atlassian")
            .expect("atlassian subcommand exists");
        let long_help = sub.render_long_help().to_string();
        assert!(long_help.contains("jiraiya"), "{long_help}");
        assert!(
            long_help.contains("https://github.com/rust-works/jiraiya"),
            "{long_help}"
        );
        assert!(
            long_help.contains("omni-dev atlassian migrate secrets"),
            "{long_help}"
        );
        assert!(long_help.contains("migrate"), "{long_help}");

        for removed in ["jira", "confluence", "convert", "auth"] {
            let hidden = sub
                .find_subcommand_mut(removed)
                .unwrap_or_else(|| panic!("hidden stub `{removed}` must be registered"));
            assert!(hidden.is_hide_set(), "`{removed}` must be hidden from help");
            let hidden_help = hidden.render_long_help().to_string();
            assert!(
                hidden_help.contains("https://github.com/rust-works/jiraiya"),
                "`{removed}` help missing URL: {hidden_help}"
            );
            assert!(
                hidden_help.contains("omni-dev atlassian migrate secrets"),
                "`{removed}` help missing migrate hint: {hidden_help}"
            );
        }
    }

    #[test]
    fn every_removed_subcommand_invocation_fails_with_moved_notice() {
        for args in [
            &["atlassian", "jira"][..],
            &["atlassian", "jira", "read", "PROJ-1"][..],
            &[
                "atlassian",
                "jira",
                "--instance",
                "https://org.atlassian.net",
                "search",
                "--jql",
                "project = ENG",
            ][..],
            &[
                "atlassian",
                "jira",
                "--profile",
                "nonexistent",
                "read",
                "PROJ-1",
            ][..],
            &[
                "--profile",
                "nonexistent",
                "atlassian",
                "jira",
                "read",
                "PROJ-1",
            ][..],
            &["atlassian", "jira", "--profile"][..],
            &["atlassian", "jira", "--help"][..],
            &["atlassian", "jira", "-h"][..],
            &["atlassian", "confluence"][..],
            &[
                "atlassian",
                "confluence",
                "read",
                "12345",
                "--output",
                "json",
            ][..],
            &["atlassian", "confluence", "--help"][..],
            &["atlassian", "convert", "to-adf", "doc.md"][..],
            &["atlassian", "convert", "--help"][..],
            &["atlassian", "auth", "status"][..],
            &["atlassian", "auth", "login", "--auth-mode", "pat"][..],
            &["atlassian", "auth", "--help"][..],
        ] {
            let cli = parse(args);
            let err = match cli.command {
                Commands::Atlassian(cmd) => {
                    assert!(cmd.is_moved_notice(), "{args:?}");
                    cmd.execute().unwrap_err()
                }
                _ => panic!("expected Commands::Atlassian for {args:?}"),
            };
            let msg = err.to_string();
            assert_eq!(msg, MOVED_NOTICE, "unexpected error for {args:?}: {msg}");
        }
    }

    #[tokio::test]
    async fn cli_execute_skips_profile_validation_for_moved_notice() {
        let cli = parse(&["--profile", "definitely-not-a-profile", "atlassian"]);
        cli.execute().await.unwrap();

        let cli = parse(&[
            "--profile",
            "definitely-not-a-profile",
            "atlassian",
            "jira",
            "read",
            "PROJ-1",
        ]);
        let err = cli.execute().await.unwrap_err();
        assert_eq!(err.to_string(), MOVED_NOTICE);
    }
}
