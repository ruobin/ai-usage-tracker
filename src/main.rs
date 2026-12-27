mod cache;
mod cli_view;
mod menubar;
mod model;
mod providers;
mod setup;
mod tui;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "ai-usage",
    version,
    about = "Monitor Claude Code, Codex, Antigravity, and Grok quota usage in your macOS menu bar or terminal."
)]
struct Cli {
    /// Emit machine-readable JSON instead of formatted terminal output (default command).
    #[arg(long)]
    json: bool,

    /// Force live API refresh (bypass short OAuth cooldown cache).
    #[arg(long)]
    force: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Print a one-shot summary table (same as running `ai-usage` with no subcommand).
    Status {
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Launch the interactive terminal UI (ratatui).
    Tui {
        /// Auto-refresh interval in seconds.
        #[arg(long, default_value_t = 120)]
        interval: u64,
    },
    /// Run in the macOS top-right menu bar (no Dock icon).
    Menubar {
        /// Background refresh interval in seconds.
        #[arg(long, default_value_t = 180)]
        interval: u64,
        /// Show detailed menu bar text including secondary pools such as Antigravity's 3P models.
        #[arg(long)]
        detailed: bool,
    },
    /// Internal statusLine hook invoked by Claude Code (reads JSON from stdin).
    ClaudeHook {
        /// Optional previous statusLine command to chain stdin into.
        #[arg(long)]
        chain: Option<String>,
    },
    /// Safely configure ~/.claude/settings.json to feed Claude Code quota updates into ai-usage.
    InstallClaudeHook {
        /// Remove the ai-usage statusLine entry from ~/.claude/settings.json.
        #[arg(long)]
        uninstall: bool,
        /// Explicit binary path to register (defaults to current executable).
        #[arg(long)]
        binary: Option<PathBuf>,
    },
    /// Install (or remove) a macOS LaunchAgent so `ai-usage menubar` starts at login.
    InstallLaunchagent {
        /// Unload and delete the LaunchAgent plist.
        #[arg(long)]
        uninstall: bool,
        /// Background refresh interval in seconds.
        #[arg(long, default_value_t = 180)]
        interval: u64,
        /// Start in detailed menu bar display mode.
        #[arg(long)]
        detailed: bool,
        /// Explicit binary path to register (defaults to current executable).
        #[arg(long)]
        binary: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        None => {
            let report = providers::collect_all(cli.force);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                cli_view::print_report(&report);
            }
        }
        Some(Commands::Status { json }) => {
            let report = providers::collect_all(cli.force);
            if json || cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                cli_view::print_report(&report);
            }
        }
        Some(Commands::Tui { interval }) => {
            tui::run(interval)?;
        }
        Some(Commands::Menubar { interval, detailed }) => {
            menubar::run(interval, detailed)?;
        }
        Some(Commands::ClaudeHook { chain }) => {
            providers::claude::run_claude_hook(chain.as_deref())?;
        }
        Some(Commands::InstallClaudeHook { uninstall, binary }) => {
            let msg = setup::install_claude_hook(uninstall, binary)?;
            println!("{msg}");
        }
        Some(Commands::InstallLaunchagent {
            uninstall,
            interval,
            detailed,
            binary,
        }) => {
            let msg = setup::install_launchagent(uninstall, interval, detailed, binary)?;
            println!("{msg}");
        }
    }

    Ok(())
}
