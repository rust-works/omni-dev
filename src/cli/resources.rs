//! `omni-dev resources` — embedded reference content (specs, etc.) shared
//! with the MCP `omni-dev://` resource family.

use std::io::Write;

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};

use crate::resources::{self, Resource};

/// Embedded resource operations.
#[derive(Parser)]
pub struct ResourcesCommand {
    /// Resources subcommand to execute.
    #[command(subcommand)]
    pub command: ResourcesSubcommands,
}

/// Resources subcommands.
#[derive(Subcommand)]
pub enum ResourcesSubcommands {
    /// Print the raw content of an embedded resource to stdout.
    Show(ShowCommand),
    /// List every embedded resource id, one per line.
    List(ListCommand),
}

/// `omni-dev resources show <id>`.
#[derive(Parser)]
pub struct ShowCommand {
    /// Resource id (an optional `omni-dev://` scheme prefix is stripped before
    /// lookup).
    pub id: String,
}

/// `omni-dev resources list`.
#[derive(Parser)]
pub struct ListCommand {}

impl ResourcesCommand {
    /// Executes the resources command.
    pub fn execute(self) -> Result<()> {
        match self.command {
            ResourcesSubcommands::Show(c) => c.execute(),
            ResourcesSubcommands::List(c) => c.execute(),
        }
    }
}

impl ShowCommand {
    /// Executes `resources show`.
    pub fn execute(self) -> Result<()> {
        show_from(&self.id, resources::REGISTRY, &mut std::io::stdout())
    }
}

/// Looks up `id` in `registry` and writes its raw content to `out`.
fn show_from(id: &str, registry: &[Resource], out: &mut impl Write) -> Result<()> {
    let canonical = normalize_id(id);
    if let Some(r) = registry.iter().find(|r| r.id == canonical) {
        // Raw content only — no header. `write!` (not `writeln!`) so a
        // trailing newline is not appended to content that may not have one.
        write!(out, "{}", r.content)?;
        Ok(())
    } else {
        let known: Vec<&str> = registry.iter().map(|r| r.id).collect();
        if known.is_empty() {
            Err(anyhow!(
                "unknown resource `{id}` (no embedded resources are registered)",
            ))
        } else {
            Err(anyhow!(
                "unknown resource `{id}`; known: {known}",
                known = known.join(", "),
            ))
        }
    }
}

impl ListCommand {
    /// Executes `resources list`.
    pub fn execute(self) -> Result<()> {
        for id in resources::ids() {
            println!("{id}");
        }
        Ok(())
    }
}

/// Strips a single leading `omni-dev://` scheme if present, returning the
/// canonical path-style id.
fn normalize_id(input: &str) -> &str {
    input.strip_prefix("omni-dev://").unwrap_or(input)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Commands};

    const SAMPLE_REGISTRY: &[Resource] = &[Resource {
        id: "specs/example",
        content: "# Example Spec\n",
        mime_type: "text/markdown",
    }];

    #[test]
    fn normalize_id_strips_scheme() {
        assert_eq!(normalize_id("omni-dev://specs/example"), "specs/example");
    }

    #[test]
    fn normalize_id_passes_through_plain() {
        assert_eq!(normalize_id("specs/example"), "specs/example");
    }

    #[test]
    fn normalize_id_strips_only_one_scheme() {
        // `strip_prefix` removes at most one occurrence.
        assert_eq!(
            normalize_id("omni-dev://omni-dev://specs/example"),
            "omni-dev://specs/example"
        );
    }

    #[test]
    fn normalize_id_does_not_strip_other_schemes() {
        assert_eq!(
            normalize_id("https://example.com/a"),
            "https://example.com/a"
        );
    }

    #[test]
    fn show_unknown_id_errors_when_registry_empty() {
        let cmd = ShowCommand {
            id: "specs/does-not-exist".into(),
        };
        let err = cmd.execute().expect_err("unknown id must error");
        let chain = format!("{err:#}");
        assert!(
            chain.contains("unknown resource") && chain.contains("no embedded resources"),
            "unexpected error: {chain}"
        );
    }

    #[test]
    fn show_from_writes_raw_content_and_lists_known_on_miss() {
        let mut buf = Vec::new();
        show_from("omni-dev://specs/example", SAMPLE_REGISTRY, &mut buf).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "# Example Spec\n");

        let mut buf = Vec::new();
        let err = show_from("specs/missing", SAMPLE_REGISTRY, &mut buf).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unknown resource `specs/missing`"), "{msg}");
        assert!(msg.contains("known: specs/example"), "{msg}");
    }

    #[test]
    fn list_command_succeeds() {
        ListCommand {}.execute().unwrap();
    }

    #[test]
    fn clap_parses_show_command() {
        let cli = Cli::try_parse_from(["omni-dev", "resources", "show", "specs/example"]).unwrap();
        match cli.command {
            Commands::Resources(ResourcesCommand {
                command: ResourcesSubcommands::Show(c),
            }) => assert_eq!(c.id, "specs/example"),
            _ => panic!("expected resources show"),
        }
    }

    #[test]
    fn clap_parses_list_command() {
        let cli = Cli::try_parse_from(["omni-dev", "resources", "list"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Resources(ResourcesCommand {
                command: ResourcesSubcommands::List(_)
            })
        ));
    }

    #[test]
    fn clap_parses_show_with_omni_dev_uri() {
        let cli =
            Cli::try_parse_from(["omni-dev", "resources", "show", "omni-dev://specs/example"])
                .unwrap();
        match cli.command {
            Commands::Resources(ResourcesCommand {
                command: ResourcesSubcommands::Show(c),
            }) => assert_eq!(c.id, "omni-dev://specs/example"),
            _ => panic!("expected resources show"),
        }
    }
}
