//! MCP Connect CLI - Bridge local MCP clients to remote MCP servers.

mod args;
mod commands;
mod headers;
#[cfg(test)]
mod mock_remote;
#[cfg(test)]
mod session_tests;

use anyhow::Result;
use args::RemoteArgs;
use clap::{Parser, Subcommand};
use mcp_proxy::log_layer::{ide_log_layer, LogSink};
use mcp_proxy::relay::ExitReason;
use tracing::{error, level_filters::LevelFilter};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

/// Exit code when the remote is lost; the IDE shows the server as failed.
const EXIT_REMOTE_LOST: i32 = 1;
/// Exit code for a removed command.
const EXIT_REMOVED: i32 = 2;

#[derive(Parser)]
#[command(name = "mcp-connect")]
#[command(about = "MCP Connect - Bridge local MCP clients to remote MCP servers")]
#[command(version = env!("CARGO_PKG_VERSION"))]
struct Cli {
    /// Remote to relay to, for quick connection (e.g., mcp-connect https://server.com/mcp)
    #[command(flatten)]
    remote: RemoteArgs,

    /// The subcommand to execute
    #[command(subcommand)]
    command: Option<Commands>,

    /// Enable debug logging for detailed troubleshooting
    #[arg(long, global = true, help = "Enable debug logging")]
    debug: bool,

    /// Set the log level (trace, debug, info, warn, error)
    #[arg(long, global = true, help = "Set log level")]
    log_level: Option<String>,
}

#[derive(Subcommand)]
enum RegistryCommands {
    /// Search for servers in the registry (only shows remote-compatible servers)
    Search {
        /// Search query
        query: String,

        #[arg(long, help = "Show all servers including STDIO-only (not compatible with mcp-connect)")]
        show_all: bool,

        #[arg(long, help = "Registry source to use (from configured sources, or 'default' for official)")]
        source: Option<String>,
    },

    /// Show detailed information about a specific server
    Show {
        /// Registry path (e.g., "modelcontextprotocol/github-mcp-server")
        registry_path: String,

        #[arg(long, help = "Registry source to use (from configured sources, or 'default' for official)")]
        source: Option<String>,
    },

    /// List all servers in the registry (only shows remote-compatible servers)
    List {
        #[arg(long, help = "Show all servers including STDIO-only (not compatible with mcp-connect)")]
        show_all: bool,

        #[arg(long, help = "Registry source to use (from configured sources, or 'default' for official)")]
        source: Option<String>,
    },

    /// Add a custom registry source
    AddSource {
        /// Name for the registry source
        name: String,

        /// Base URL of the registry (e.g., "https://registry.example.com")
        #[arg(long)]
        url: String,

        /// API version (e.g., "v1", "v0.1"). If not specified, uses default.
        #[arg(long)]
        api_version: Option<String>,
    },

    /// List all configured registry sources
    ListSources,

    /// Remove a custom registry source
    RemoveSource {
        /// Registry source name to remove
        name: String,

        #[arg(long, help = "Skip confirmation prompt")]
        force: bool,
    },

    /// Set the default registry source to use
    SetDefaultSource {
        /// Registry source name (use "default" for official MCP registry)
        name: String,
    },
}

#[derive(Subcommand)]
enum ConfigCommands {
    /// Add a new server to configuration
    Add {
        /// Local name for the server
        name: String,

        /// Registry path (optional, e.g., "modelcontextprotocol/github-mcp-server")
        registry_path: Option<String>,

        #[arg(long, help = "Add from GitHub registry URL")]
        from_url: Option<String>,

        #[arg(long, help = "Interactive search mode")]
        search: bool,

        #[arg(long, help = "Custom server URL (for non-registry servers)")]
        url: Option<String>,

        #[arg(long, help = "Authorization header value")]
        auth_header: Option<String>,
    },

    /// List all configured servers
    List,

    /// Show details of a specific server
    Show {
        /// Server name
        name: String,
    },

    /// Remove a server from configuration
    Remove {
        /// Server name
        name: String,

        #[arg(long, help = "Skip confirmation prompt")]
        force: bool,
    },

    /// Test connectivity to server(s)
    Test {
        /// Server name (optional, omit to use --all)
        name: Option<String>,

        #[arg(long, help = "Test all configured servers")]
        all: bool,
    },

    /// Validate configuration file
    Validate,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize new mcp-connect configuration
    Init {
        #[arg(long, help = "Overwrite existing configuration")]
        force: bool,
    },

    /// Search and browse the MCP Registry
    Registry {
        #[command(subcommand)]
        command: RegistryCommands,
    },

    /// Manage server configurations
    Config {
        #[command(subcommand)]
        command: ConfigCommands,
    },

    /// Start multiplexing server (serves all configured servers)
    Serve,

    /// Generate IDE-specific configuration
    Generate {
        #[arg(long, help = "Target IDE (zed, vscode, cursor)")]
        ide: String,

        #[arg(long, help = "Output path for generated config")]
        output: Option<String>,
    },

    /// Relay stdio to one remote MCP server
    Proxy {
        #[arg(long, help = "Remote server endpoint (or give it as the URL argument)")]
        endpoint: Option<String>,

        #[command(flatten)]
        remote: RemoteArgs,
    },

    /// Removed: rotating one session across remotes breaks it
    #[command(hide = true)]
    LoadBalance {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Test connection to a remote MCP server
    Test {
        #[arg(long, help = "Remote server endpoint (or give it as the URL argument)")]
        endpoint: Option<String>,

        #[command(flatten)]
        remote: RemoteArgs,
    },

    /// Sign in to an OAuth remote from a terminal
    Auth {
        #[arg(long, hide = true)]
        endpoint: Option<String>,

        #[arg(long, help = "Remove the saved sign in instead of signing in")]
        clear: bool,

        #[command(flatten)]
        remote: RemoteArgs,
    },

    /// Update mcp-connect to the latest version
    Update {
        #[arg(long, help = "Force update even if already on latest version")]
        force: bool,

        #[arg(long, help = "Only check for updates without installing")]
        check: bool,

        #[arg(long, help = "Enable daily auto-update")]
        auto: Option<bool>,
    },
}


/// The MCP level name for `--log-level`, which uses tracing's names.
fn mcp_level(log_level: &str) -> Result<&'static str> {
    match log_level {
        "trace" | "debug" => Ok("debug"),
        "info" => Ok("info"),
        "warn" => Ok("warning"),
        "error" => Ok("error"),
        other => Err(anyhow::anyhow!("Invalid log level: {other}")),
    }
}

/// stderr gets warnings, or everything with `--debug`; the IDE gets our logs
/// through the relay once it allows them. stdout stays the MCP stream.
fn setup_logging(debug: bool, log_level: Option<String>) -> Result<LogSink> {
    let stderr_level = if debug { LevelFilter::TRACE } else { LevelFilter::WARN };
    let stderr = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_filter(stderr_level);

    let (ide, log) = ide_log_layer();
    log.set_level(mcp_level(log_level.as_deref().unwrap_or("info"))?);

    tracing_subscriber::registry().with(stderr).with(ide).try_init()?;
    Ok(log)
}

fn exit_code(reason: &ExitReason) -> i32 {
    match reason {
        ExitReason::Eof | ExitReason::Signal => 0,
        ExitReason::RemoteLost(why) => {
            eprintln!("mcp-connect: remote connection lost: {why}; reconnect the server in your client");
            EXIT_REMOTE_LOST
        }
    }
}

async fn proxy(remote: &RemoteArgs, endpoint: Option<&str>, log: LogSink) -> Result<ExitReason> {
    let options = remote.options(endpoint)?;
    let oauth = remote.oauth(&options.url)?;
    commands::proxy::run_proxy(options, oauth, log).await
}

/// Commands whose stdout is the MCP stream. An update check there delays
/// the handshake, and a finished update exits the server under the IDE.
fn serves_stdio(cli: &Cli) -> bool {
    if cli.remote.url.is_some() {
        return true;
    }
    matches!(
        cli.command,
        Some(Commands::Proxy { .. } | Commands::LoadBalance { .. } | Commands::Serve)
    )
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse_from(args::normalize_argv(std::env::args().collect()));

    let log = setup_logging(cli.debug, cli.log_level.clone())?;

    // Daily auto-update check (if enabled)
    if !serves_stdio(&cli) && commands::update::check_and_auto_update().await {
        // Update was performed, user should restart
        return Ok(());
    }

    // Quick connection mode: mcp-connect <url>
    if cli.command.is_none() && cli.remote.url.is_some() {
        let reason = proxy(&cli.remote, None, log).await?;
        std::process::exit(exit_code(&reason));
    }

    let Some(command) = cli.command else {
        eprintln!("Usage: mcp-connect <URL> or mcp-connect <COMMAND>");
        eprintln!("Run 'mcp-connect --help' for more information.");
        std::process::exit(1);
    };

    let result = match command {
        Commands::Init { force } => {
            commands::init::init(force)
        }

        Commands::Registry { command } => {
            match command {
                RegistryCommands::Search { query, show_all, source } => {
                    commands::registry::search(&query, !show_all, source.as_deref()).await
                }
                RegistryCommands::Show { registry_path, source } => {
                    commands::registry::show(&registry_path, source.as_deref()).await
                }
                RegistryCommands::List { show_all, source } => {
                    commands::registry::list(!show_all, source.as_deref()).await
                }
                RegistryCommands::AddSource { name, url, api_version } => {
                    commands::registry::add_source(&name, &url, api_version.as_deref()).await
                }
                RegistryCommands::ListSources => {
                    commands::registry::list_sources()
                }
                RegistryCommands::RemoveSource { name, force } => {
                    commands::registry::remove_source(&name, force).await
                }
                RegistryCommands::SetDefaultSource { name } => {
                    commands::registry::set_default_source(&name).await
                }
            }
        }

        Commands::Config { command } => {
            match command {
                ConfigCommands::Add {
                    name,
                    registry_path,
                    from_url,
                    search,
                    url,
                    auth_header,
                } => {
                    commands::config::add(name, registry_path, from_url, search, url, auth_header).await
                }
                ConfigCommands::List => {
                    commands::config::list()
                }
                ConfigCommands::Show { name } => {
                    commands::config::show(&name)
                }
                ConfigCommands::Remove { name, force } => {
                    commands::config::remove(&name, force)
                }
                ConfigCommands::Test { name, all } => {
                    commands::config::test(name, all).await
                }
                ConfigCommands::Validate => {
                    commands::config::validate()
                }
            }
        }

        Commands::Serve => {
            commands::serve::serve(cli.debug).await
        }

        Commands::Generate { ide, output } => {
            use std::str::FromStr;
            let ide_type = commands::generate::IdeType::from_str(&ide)?;
            commands::generate::generate(ide_type, output)
        }

        Commands::Proxy { endpoint, remote } => {
            let reason = proxy(&remote, endpoint.as_deref(), log).await?;
            std::process::exit(exit_code(&reason));
        }

        Commands::LoadBalance { .. } => {
            eprintln!("mcp-connect: load-balance was removed; use `mcp-connect proxy --endpoint <url>`");
            std::process::exit(EXIT_REMOVED);
        }

        Commands::Test { endpoint, remote } => {
            let options = remote.options(endpoint.as_deref())?;
            let oauth = remote.oauth(&options.url)?;
            commands::proxy::test_connection(options, oauth).await
        }

        Commands::Auth { endpoint, clear, remote } => {
            let options = remote.options(endpoint.as_deref())?;
            match remote.oauth(&options.url)? {
                Some(oauth) => commands::proxy::run_auth(&options.url, oauth, clear).await,
                None => Err(anyhow::anyhow!("auth signs in with OAuth; drop --auth-token, --api-key and --header")),
            }
        }

        Commands::Update { force, check, auto } => {
            if let Some(enabled) = auto {
                commands::update::set_auto_update(enabled)
            } else if check {
                commands::update::version_check().await
            } else {
                commands::update::run_update(force).await
            }
        }
    };

    if let Err(e) = result {
        error!("Application error: {}", e);
        std::process::exit(1);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_no_update_check_on_stdio() {
        let stdio = |args: &[&str]| serves_stdio(&Cli::parse_from(args));

        assert!(stdio(&["mcp-connect", "https://example.com/mcp"]));
        assert!(stdio(&["mcp-connect", "proxy", "--endpoint", "https://example.com/mcp"]));
        assert!(stdio(&["mcp-connect", "serve"]));
        assert!(!stdio(&["mcp-connect", "config", "list"]));
    }
}
