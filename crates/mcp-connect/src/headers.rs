//! Headers from the command line, in mcp-connect's and `mcp-remote`'s forms.

use anyhow::{bail, Context, Result};
use mcp_config::expand_env_vars;
use std::path::Path;

const AUTHORIZATION: &str = "Authorization";
const API_KEY_HEADER: &str = "X-API-Key";

/// Splits `Name: value` (space after the colon optional) and expands `${VAR}`.
fn parse_one(raw: &str) -> Result<(String, String)> {
    let (name, value) = raw
        .split_once(':')
        .with_context(|| format!("invalid header {raw:?}, expected Name: value"))?;
    let name = name.trim();
    if name.is_empty() {
        bail!("invalid header {raw:?}, empty name");
    }
    Ok((name.to_string(), expand_env_vars(value.trim())))
}

/// One `Name: value` per line; blank lines and `#` comments are skipped.
fn parse_file(path: &Path) -> Result<Vec<(String, String)>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read header file {}", path.display()))?;
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(parse_one)
        .collect()
}

/// Every header source on the command line, in a fixed order.
pub struct HeaderArgs<'a> {
    /// mcp-connect's `--headers k:v,k:v`.
    pub list: &'a [String],
    /// `mcp-remote`'s repeatable `--header "Name: value"`.
    pub single: &'a [String],
    pub file: Option<&'a Path>,
    pub auth_token: Option<&'a str>,
    pub api_key: Option<&'a str>,
}

/// The headers to send on every request. A token wins over an API key, as before.
pub fn collect(args: &HeaderArgs) -> Result<Vec<(String, String)>> {
    let mut headers = Vec::new();
    for raw in args.list.iter().chain(args.single) {
        headers.push(parse_one(raw)?);
    }
    if let Some(path) = args.file {
        headers.extend(parse_file(path)?);
    }

    if let Some(token) = args.auth_token {
        headers.push((AUTHORIZATION.to_string(), format!("Bearer {token}")));
    } else if let Some(key) = args.api_key {
        headers.push((API_KEY_HEADER.to_string(), key.to_string()));
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_header_forms() {
        std::env::set_var("MCP_CONNECT_HEADER_TEST", "abc");
        let file = std::env::temp_dir().join(format!("mcp-connect-headers-{}", std::process::id()));
        std::fs::write(&file, "# comment\nX-From-File: 1\n\n").unwrap();

        let headers = collect(&HeaderArgs {
            list: &["X-List:2".to_string()],
            single: &[
                "Authorization:Bearer ${MCP_CONNECT_HEADER_TEST}".to_string(),
                "X-Unset: ${MCP_CONNECT_NOT_SET}".to_string(),
            ],
            file: Some(&file),
            auth_token: None,
            api_key: Some("k"),
        })
        .unwrap();
        std::fs::remove_file(&file).unwrap();

        let pairs: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        assert_eq!(
            pairs,
            [
                ("X-List", "2"),
                ("Authorization", "Bearer abc"),
                ("X-Unset", "${MCP_CONNECT_NOT_SET}"),
                ("X-From-File", "1"),
                ("X-API-Key", "k"),
            ]
        );
    }
}
