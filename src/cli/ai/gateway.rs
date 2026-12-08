//! Anthropic gateway CLI stub pointing to `airmate`.
//!
//! The Anthropic Messages gateway has been removed from omni-dev in favour of
//! [airmate](https://github.com/rust-works/airmate) (#2302). `omni-dev ai
//! gateway` and hidden stubs for `serve`, `env`, and `fields` accept any
//! arguments or flags and exit non-zero with a stderr-only pointer to
//! `airmate`, leaving stdout empty so an existing
//! `eval "$(omni-dev ai gateway env)"` evaluates nothing.

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

/// Short one-line summary for `omni-dev ai --help` and `-h`.
pub const REMOVED_ABOUT: &str =
    "The Anthropic gateway has been removed from omni-dev. Use airmate instead: \
     https://github.com/rust-works/airmate";

/// Full notice printed by `omni-dev ai gateway`, `omni-dev ai gateway --help`,
/// and any removed gateway subcommand.
pub const REMOVED_NOTICE: &str = "\
The Anthropic gateway has been removed from omni-dev.
Use airmate instead:
https://github.com/rust-works/airmate

Install it with:
  cargo install --git https://github.com/rust-works/airmate airmate";

/// The Anthropic gateway has been removed from omni-dev.
#[derive(Parser)]
#[command(
    about = REMOVED_ABOUT,
    long_about = REMOVED_NOTICE,
    subcommand_precedence_over_arg = true,
    args_conflicts_with_subcommands = true,
    ignore_errors = true
)]
pub struct GatewayCommand {
    /// Ignored; the Anthropic gateway has been removed in favour of `airmate`.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        num_args = 0..,
        hide = true
    )]
    args: Vec<String>,

    /// The gateway subcommand to execute.
    #[command(subcommand)]
    pub command: Option<GatewaySubcommands>,
}

/// Arguments of a removed gateway subcommand.
///
/// Accepts and ignores every argument or flag (including `--help`) so every
/// historical invocation prints [`REMOVED_NOTICE`] to stderr and exits
/// non-zero instead of clap's "unrecognized subcommand".
#[derive(Parser)]
#[command(
    disable_help_flag = true,
    disable_help_subcommand = true,
    ignore_errors = true
)]
pub struct RemovedSubcommand {
    /// Ignored; the subcommand has been removed in favour of `airmate`.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        num_args = 0..,
        hide = true
    )]
    args: Vec<String>,
}

impl RemovedSubcommand {
    /// Always fails with [`REMOVED_NOTICE`] (printed to stderr only).
    fn execute(self) -> Result<()> {
        bail!("{REMOVED_NOTICE}");
    }
}

/// Removed gateway subcommands.
#[derive(Subcommand)]
pub enum GatewaySubcommands {
    /// Removed in favour of `airmate`.
    #[command(hide = true, about = REMOVED_ABOUT, long_about = REMOVED_NOTICE)]
    Serve(RemovedSubcommand),
    /// Removed in favour of `airmate`.
    #[command(hide = true, about = REMOVED_ABOUT, long_about = REMOVED_NOTICE)]
    Env(RemovedSubcommand),
    /// Removed in favour of `airmate`.
    #[command(hide = true, about = REMOVED_ABOUT, long_about = REMOVED_NOTICE)]
    Fields(RemovedSubcommand),
}

impl GatewayCommand {
    /// Executes the gateway command, always failing with [`REMOVED_NOTICE`] so
    /// the notice goes to stderr only and stdout stays empty.
    pub fn execute(self) -> Result<()> {
        match self.command {
            None => bail!("{REMOVED_NOTICE}"),
            Some(
                GatewaySubcommands::Serve(cmd)
                | GatewaySubcommands::Env(cmd)
                | GatewaySubcommands::Fields(cmd),
            ) => cmd.execute(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::cli::ai::{AiCommand, AiSubcommands};
    use crate::cli::{Cli, Commands};
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Cli {
        let mut argv = vec!["omni-dev"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv).unwrap()
    }

    #[tokio::test]
    async fn bare_gateway_and_extra_args_fail_with_removed_notice() {
        for args in [
            &["ai", "gateway"][..],
            &["ai", "gateway", "--port", "9997"][..],
            &["ai", "gateway", "anything", "--flag", "val"][..],
            &["--profile", "definitely-not-a-profile", "ai", "gateway"][..],
            &[
                "ai",
                "gateway",
                "--profile",
                "definitely-not-a-profile",
                "--port",
                "9997",
            ][..],
            &["ai", "gateway", "--profile"][..],
        ] {
            let cli = parse(args);
            assert!(
                matches!(
                    cli.command,
                    Commands::Ai(AiCommand {
                        command: AiSubcommands::Gateway(GatewayCommand { command: None, .. })
                    })
                ),
                "{args:?}"
            );
            let err = cli.execute().await.unwrap_err();
            assert_eq!(err.to_string(), REMOVED_NOTICE, "{args:?}");
        }
    }

    #[test]
    fn help_shows_removed_notice_and_hides_all_removed_subcommands() {
        let mut root = Cli::command();
        let ai = root
            .find_subcommand_mut("ai")
            .expect("ai subcommand exists");
        let sub = ai
            .find_subcommand_mut("gateway")
            .expect("gateway subcommand exists");
        let long_help = sub.render_long_help().to_string();
        assert!(long_help.contains("airmate"), "{long_help}");
        assert!(
            long_help.contains("https://github.com/rust-works/airmate"),
            "{long_help}"
        );
        assert!(
            long_help.contains("cargo install --git https://github.com/rust-works/airmate airmate"),
            "{long_help}"
        );

        for removed in ["serve", "env", "fields"] {
            let hidden = sub
                .find_subcommand_mut(removed)
                .expect("hidden stub must be registered");
            assert!(hidden.is_hide_set(), "`{removed}` must be hidden from help");
            let hidden_help = hidden.render_long_help().to_string();
            assert!(
                hidden_help.contains("https://github.com/rust-works/airmate"),
                "`{removed}` help missing URL: {hidden_help}"
            );
        }
    }

    #[tokio::test]
    async fn every_removed_subcommand_invocation_fails_with_removed_notice() {
        for args in [
            &["ai", "gateway", "serve"][..],
            &[
                "ai",
                "gateway",
                "serve",
                "--port",
                "9997",
                "--upstream-url",
                "http://localhost:11434",
                "--upstream-protocol",
                "responses",
                "--flavor",
                "fireworks",
                "--model",
                "m",
                "--map",
                "a=b",
            ][..],
            &["ai", "gateway", "serve", "--help"][..],
            &["ai", "gateway", "serve", "-h"][..],
            &["ai", "gateway", "serve", "--profile", "nonexistent"][..],
            &["--profile", "nonexistent", "ai", "gateway", "serve"][..],
            &["ai", "gateway", "serve", "--profile"][..],
            &["ai", "gateway", "env"][..],
            &["ai", "gateway", "env", "--port", "9997", "--format", "json"][..],
            &["ai", "gateway", "env", "--help"][..],
            &["ai", "gateway", "env", "-h"][..],
            &["--profile", "nonexistent", "ai", "gateway", "env"][..],
            &["ai", "gateway", "fields"][..],
            &["ai", "gateway", "fields", "--help"][..],
            &["ai", "gateway", "fields", "-h"][..],
            &["--profile", "nonexistent", "ai", "gateway", "fields"][..],
        ] {
            let cli = parse(args);
            assert!(
                matches!(
                    cli.command,
                    Commands::Ai(AiCommand {
                        command: AiSubcommands::Gateway(_)
                    })
                ),
                "{args:?}"
            );
            let err = cli.execute().await.unwrap_err();
            assert_eq!(
                err.to_string(),
                REMOVED_NOTICE,
                "unexpected error for {args:?}"
            );
        }
    }
}
