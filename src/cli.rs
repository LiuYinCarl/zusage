//! Command-line interface definitions (clap derive).

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "zusage",
    version,
    about = "Track usage frequency and time distribution of your CLI tools (cargo / brew / go / manual), across machines",
    long_about = "zusage discovers CLI tools installed via cargo, Homebrew and Go, lets you add manual\n\
                  entries, captures usage from shell histories and an optional real-time shell hook,\n\
                  and shows frequency + time-distribution charts in a TUI or plain text."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Capture new history diff (used by the background agent; safe to run often).
    Capture {
        /// Ingest a foreign history file (copied from another machine) instead
        /// of the local histories. Format: zsh | bash | fish | hook.
        #[arg(value_name = "FILE")]
        file: Option<PathBuf>,
        /// Host id to attribute foreign-file events to.
        #[arg(long)]
        host: Option<String>,
        /// Force a full re-read of all sources (dedup still applies).
        #[arg(long)]
        force: bool,
    },
    /// Rescan tools and capture new events, printing a summary.
    Scan,
    /// List tracked tools as a plain-text table.
    List {
        /// Sort column: uses | name | last | source
        #[arg(long, default_value = "uses")]
        sort: String,
        /// Only show tools used on this host (id or hostname).
        #[arg(long)]
        host: Option<String>,
        /// Only show tools from this source: cargo | brew | go | manual.
        #[arg(long)]
        source: Option<String>,
    },
    /// Show plain-text stats and ASCII charts for one tool.
    Stats {
        name: String,
        /// Timeline window in days.
        #[arg(long, default_value_t = 30)]
        days: u32,
        /// Only count this host (id or hostname).
        #[arg(long)]
        host: Option<String>,
    },
    /// Add a manual tool (or an alias).
    Add {
        name: String,
        /// Binary path (defaults to `which <name>`).
        #[arg(long)]
        path: Option<PathBuf>,
        /// Treat this entry as an alias of another tool; usage counts go to it.
        #[arg(long)]
        alias_of: Option<String>,
    },
    /// Remove a tool from tracking.
    Remove { name: String },
    /// Import an events.log or stats.json from another machine.
    Import { file: PathBuf },
    /// Install / uninstall the real-time shell hook.
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
    /// Install / uninstall the background capture agent (launchd / systemd / cron).
    Agent {
        #[command(subcommand)]
        action: AgentAction,
    },
    /// Diagnose history configuration and data-source health.
    Doctor {
        /// Append suggested fixes to rc files (with markers).
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum HookAction {
    /// Install the hook for a shell (default: detect from $SHELL).
    Install {
        /// Which shell to target: zsh | bash | fish.
        #[arg(long)]
        shell: Option<String>,
    },
    /// Remove the hook from the rc file.
    Uninstall {
        /// Which shell to target: zsh | bash | fish.
        #[arg(long)]
        shell: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum AgentAction {
    /// Install the capture agent.
    Install {
        /// Capture interval in seconds (default 600).
        #[arg(long, default_value_t = 600)]
        interval: u64,
    },
    /// Remove the capture agent.
    Uninstall,
    /// Show whether the agent is installed.
    Status,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_parses_all_commands() {
        use clap::Parser;
        let c: Cli = Cli::parse_from(["zusage"]);
        assert!(c.command.is_none());

        let c = Cli::parse_from(["zusage", "capture"]);
        assert!(matches!(
            c.command,
            Some(Command::Capture { file: None, .. })
        ));

        let c = Cli::parse_from([
            "zusage",
            "capture",
            "/tmp/f.hist",
            "--host",
            "h-x",
            "--force",
        ]);
        match c.command.unwrap() {
            Command::Capture { file, host, force } => {
                assert_eq!(file, Some(PathBuf::from("/tmp/f.hist")));
                assert_eq!(host.as_deref(), Some("h-x"));
                assert!(force);
            }
            _ => panic!("expected capture"),
        }

        let c = Cli::parse_from([
            "zusage", "list", "--sort", "name", "--host", "h", "--source", "brew",
        ]);
        match c.command.unwrap() {
            Command::List { sort, host, source } => {
                assert_eq!(sort, "name");
                assert_eq!(host.as_deref(), Some("h"));
                assert_eq!(source.as_deref(), Some("brew"));
            }
            _ => panic!("expected list"),
        }

        let c = Cli::parse_from(["zusage", "stats", "rg", "--days", "7", "--host", "h"]);
        match c.command.unwrap() {
            Command::Stats { name, days, host } => {
                assert_eq!(name, "rg");
                assert_eq!(days, 7);
                assert_eq!(host.as_deref(), Some("h"));
            }
            _ => panic!("expected stats"),
        }

        let c = Cli::parse_from([
            "zusage",
            "add",
            "mytool",
            "--path",
            "/x/y",
            "--alias-of",
            "ls",
        ]);
        match c.command.unwrap() {
            Command::Add {
                name,
                path,
                alias_of,
            } => {
                assert_eq!(name, "mytool");
                assert_eq!(path, Some(PathBuf::from("/x/y")));
                assert_eq!(alias_of.as_deref(), Some("ls"));
            }
            _ => panic!("expected add"),
        }

        let c = Cli::parse_from(["zusage", "remove", "mytool"]);
        assert!(matches!(c.command, Some(Command::Remove { name }) if name == "mytool"));

        let c = Cli::parse_from(["zusage", "import", "events.log"]);
        assert!(matches!(c.command, Some(Command::Import { file }) if file == *"events.log"));

        let c = Cli::parse_from(["zusage", "hook", "install", "--shell", "zsh"]);
        match c.command.unwrap() {
            Command::Hook { action } => match action {
                HookAction::Install { shell } => assert_eq!(shell.as_deref(), Some("zsh")),
                _ => panic!("expected install"),
            },
            _ => panic!("expected hook"),
        }

        let c = Cli::parse_from(["zusage", "hook", "uninstall"]);
        match c.command.unwrap() {
            Command::Hook { action } => assert!(matches!(action, HookAction::Uninstall { .. })),
            _ => panic!("expected hook"),
        }

        let c = Cli::parse_from(["zusage", "agent", "status"]);
        match c.command.unwrap() {
            Command::Agent { action } => assert!(matches!(action, AgentAction::Status)),
            _ => panic!("expected agent"),
        }

        let c = Cli::parse_from(["zusage", "agent", "install", "--interval", "300"]);
        match c.command.unwrap() {
            Command::Agent { action } => match action {
                AgentAction::Install { interval } => assert_eq!(interval, 300),
                _ => panic!("expected install"),
            },
            _ => panic!("expected agent"),
        }

        let c = Cli::parse_from(["zusage", "doctor", "--apply"]);
        assert!(matches!(c.command, Some(Command::Doctor { apply: true })));
    }

    #[test]
    fn cli_command_has_no_conflicts() {
        Cli::command().debug_assert();
    }
}
