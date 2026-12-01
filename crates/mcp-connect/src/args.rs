//! Arguments shared by every command that reaches one remote.
//!
//! The URL form, `proxy` and `test` take the same set, and accept the
//! arguments `mcp-remote` takes, so a config can swap the package name.

use crate::headers::{self, HeaderArgs};
use anyhow::{bail, Result};
use clap::Args;
use mcp_client::remote_options::{RemoteOptions, TransportOrder};
use std::path::PathBuf;
use std::time::Duration;
use tracing::warn;

const SUBCOMMAND_PROXY: &str = "proxy";
const NPX_YES: &str = "-y";
/// Flags every command takes besides `RemoteArgs`.
const GLOBAL_FLAGS: [&str; 5] = ["debug", "log-level", "help", "version", "endpoint"];

fn parse_transport(value: &str) -> Result<TransportOrder, String> {
    match value {
        "http-first" | "http" => Ok(TransportOrder::HttpFirst),
        "sse-first" => Ok(TransportOrder::SseFirst),
        "http-only" => Ok(TransportOrder::HttpOnly),
        "sse-only" => Ok(TransportOrder::SseOnly),
        "stdio" | "tcp" => Err(format!("{value} transports were removed; use http-first or sse-only")),
        other => Err(format!("unknown transport {other:?}; use http-first, sse-first, http-only or sse-only")),
    }
}

#[derive(Args, Debug, Clone, Default)]
pub struct RemoteArgs {
    /// Remote server URL
    #[arg(value_name = "URL")]
    pub url: Option<String>,

    /// OAuth callback port, as `mcp-remote`'s second argument
    #[arg(value_name = "PORT")]
    pub port: Option<String>,

    /// HTTP headers as key:value, comma separated
    #[arg(long, value_delimiter = ',')]
    pub headers: Vec<String>,

    /// One header as "Name: value"; ${VAR} is read from the environment
    #[arg(long = "header")]
    pub header: Vec<String>,

    /// File with one "Name: value" header per line
    #[arg(long)]
    pub header_file: Option<PathBuf>,

    /// Bearer token
    #[arg(long)]
    pub auth_token: Option<String>,

    /// API key, sent as X-API-Key
    #[arg(long)]
    pub api_key: Option<String>,

    #[arg(long)]
    pub user_agent: Option<String>,

    /// Seconds to wait for each reply; no limit by default
    #[arg(long)]
    pub timeout: Option<u64>,

    /// http-first, sse-first, http-only or sse-only
    #[arg(long, value_parser = parse_transport, default_value = "http-first")]
    pub transport: TransportOrder,

    #[arg(long, hide = true, value_delimiter = ',')]
    pub fallbacks: Vec<String>,

    #[arg(long, hide = true)]
    pub retry_attempts: Option<u32>,

    #[arg(long, hide = true)]
    pub retry_delay: Option<u64>,
}

impl RemoteArgs {
    fn warn_deprecated(&self) {
        if !self.fallbacks.is_empty() {
            warn!("--fallbacks is no longer used and is ignored");
        }
        if self.retry_attempts.is_some() || self.retry_delay.is_some() {
            warn!("--retry-attempts and --retry-delay are no longer used and are ignored");
        }
        if let Some(port) = &self.port {
            if port.parse::<u16>().is_err() {
                warn!("ignoring {port:?}: the second argument must be a callback port");
            }
        }
    }

    /// The remote this command talks to; `endpoint` is the `--endpoint` flag.
    pub fn options(&self, endpoint: Option<&str>) -> Result<RemoteOptions> {
        let Some(url) = endpoint.or(self.url.as_deref()) else {
            bail!("no remote URL given");
        };
        self.warn_deprecated();

        let headers = headers::collect(&HeaderArgs {
            list: &self.headers,
            single: &self.header,
            file: self.header_file.as_deref(),
            auth_token: self.auth_token.as_deref(),
            api_key: self.api_key.as_deref(),
        })?;
        let user_agent = self
            .user_agent
            .clone()
            .unwrap_or_else(|| format!("mcp-connect/{}", env!("CARGO_PKG_VERSION")));

        Ok(RemoteOptions {
            url: url.to_string(),
            headers,
            user_agent: Some(user_agent),
            transport: self.transport,
            timeout: self.timeout.map(Duration::from_secs),
        })
    }
}

fn known_flags() -> Vec<String> {
    let command = RemoteArgs::augment_args(clap::Command::new("remote"));
    command
        .get_arguments()
        .filter_map(|arg| arg.get_long().map(str::to_string))
        .chain(GLOBAL_FLAGS.iter().map(|f| f.to_string()))
        .collect()
}

fn is_url(arg: &str) -> bool {
    arg.starts_with("http://") || arg.starts_with("https://")
}

/// Makes `mcp-remote` style argv parse: only for the URL form and `proxy`.
///
/// Drops `-y`, splits `"--flag value"` written as one argument, and drops
/// flags we do not know (with a warning) together with their value, as
/// `mcp-remote` ignores flags it does not know.
pub fn normalize_argv(argv: Vec<String>) -> Vec<String> {
    let first = argv.iter().skip(1).find(|a| *a != NPX_YES);
    let applies = first.is_some_and(|a| is_url(a) || a == SUBCOMMAND_PROXY);
    if !applies {
        return argv;
    }

    let split: Vec<String> = argv
        .into_iter()
        .filter(|a| a != NPX_YES)
        .flat_map(|a| match a.split_once(' ') {
            Some((flag, value)) if a.starts_with("--") => vec![flag.to_string(), value.to_string()],
            _ => vec![a],
        })
        .collect();

    let known = known_flags();
    let mut out = Vec::with_capacity(split.len());
    let mut args = split.into_iter().peekable();
    while let Some(arg) = args.next() {
        let Some(flag) = arg.strip_prefix("--") else {
            out.push(arg);
            continue;
        };
        let name = flag.split_once('=').map_or(flag, |(n, _)| n);
        if known.iter().any(|k| k == name) {
            out.push(arg);
            continue;
        }

        warn!("ignoring unknown flag --{name}");
        let has_value = !flag.contains('=');
        let next_is_value = args
            .peek()
            .is_some_and(|n| !n.starts_with('-') && !is_url(n) && n.parse::<u16>().is_err());
        if has_value && next_is_value {
            args.next();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Commands};
    use clap::Parser;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let argv = args.iter().map(|a| a.to_string()).collect();
        Cli::try_parse_from(normalize_argv(argv))
    }

    #[test]
    fn test_mcp_remote_argv() {
        std::env::set_var("MCP_CONNECT_ARGS_TOKEN", "t1");
        let cli = parse(&[
            "mcp-connect", "-y", "https://mcp.linear.app/mcp", "3334",
            "--header", "Authorization:Bearer ${MCP_CONNECT_ARGS_TOKEN}",
            "--transport sse-only", "--silent", "--unknown-flag", "value",
        ])
        .unwrap();

        let options = cli.remote.options(None).unwrap();
        assert_eq!(options.url, "https://mcp.linear.app/mcp");
        assert_eq!(cli.remote.port.as_deref(), Some("3334"));
        assert_eq!(options.headers, [("Authorization".to_string(), "Bearer t1".to_string())]);
        assert_eq!(options.transport, TransportOrder::SseOnly);
    }

    #[test]
    fn test_subcommands() {
        let cli = parse(&["mcp-connect", "test", "--endpoint", "https://x.example/mcp", "--transport", "http"]).unwrap();
        let Some(Commands::Test { remote, .. }) = cli.command else { panic!("expected test") };
        assert_eq!(remote.transport, TransportOrder::HttpFirst);

        assert!(parse(&["mcp-connect", "test", "--endpoint", "https://x.example/mcp", "--transport", "stdio"]).is_err());

        // Other commands are left to clap as they are
        assert!(parse(&["mcp-connect", "registry", "list", "--show-all"]).is_ok());
        assert!(parse(&["mcp-connect", "config", "list", "--unknown"]).is_err());
    }
}
