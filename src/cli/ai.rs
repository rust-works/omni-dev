//! AI commands.

mod chat;
mod claude;
mod gateway;
pub(crate) mod jev;

pub use chat::{run_chat, ChatCommand};
pub use claude::skills::{run_clean, run_status, run_sync, OutputFormat, SkillsFormat};

use anyhow::Result;
use clap::{Parser, Subcommand};

/// AI operations.
#[derive(Parser)]
pub struct AiCommand {
    /// The AI subcommand to execute.
    #[command(subcommand)]
    pub command: AiSubcommands,
}

/// AI subcommands.
#[derive(Subcommand)]
pub enum AiSubcommands {
    /// Interactive AI chat session.
    Chat(ChatCommand),
    /// Claude Code diagnostics and inspection.
    Claude(claude::ClaudeCommand),
    /// The Anthropic gateway has been removed in favour of airmate.
    #[command(
        about = gateway::REMOVED_ABOUT,
        long_about = gateway::REMOVED_NOTICE,
    )]
    Gateway(gateway::GatewayCommand),
    /// TypeSafe Jev typed judgments (choice, score, yes/no).
    Jev(jev::JevCommand),
}

impl AiCommand {
    /// Executes the AI command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            AiSubcommands::Chat(cmd) => cmd.execute().await,
            AiSubcommands::Claude(cmd) => cmd.execute(),
            AiSubcommands::Gateway(cmd) => cmd.execute(),
            AiSubcommands::Jev(cmd) => cmd.execute().await,
        }
    }
}
