//! Ready-to-paste MCP client settings for Claude Code and Claude Desktop (P8-T1): used by
//! the app's "Copy Claude Code config" buttons and `dailies-mcp-stdio --print-config`.
//!
//! Two ways in:
//! - **stdio** (recommended): the client runs `dailies-mcp-stdio`, which reads the token
//!   from the config dir itself, so no secret ends up in the client's config;
//! - **HTTP**: the client talks to `http://127.0.0.1:<port>/mcp` directly and must send
//!   `Authorization: Bearer <token>` (the per-install token in `<config dir>/api-token`).

use std::path::Path;

use serde::Serialize;

/// Path of the MCP endpoint on the service's loopback listener.
pub const MCP_PATH: &str = "/mcp";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpClientConfig {
    /// The streamable-HTTP endpoint.
    pub http_url: String,
    /// Full path of the stdio shim.
    pub stdio_command: String,
    /// `claude mcp add …` for the stdio shim (no secret in it).
    pub claude_code_stdio: String,
    /// `claude mcp add --transport http …` (contains the token: treat as a secret).
    pub claude_code_http: String,
    /// The `mcpServers` entry for Claude Desktop's `claude_desktop_config.json`.
    pub claude_desktop_json: String,
}

/// `stdio_exe`: where `dailies-mcp-stdio` is; `port`: the service's HTTP port.
/// `config_dir`: passed to the shim only when it isn't the default one.
pub fn client_config(
    stdio_exe: &Path,
    port: u16,
    token: &str,
    config_dir: Option<&Path>,
) -> McpClientConfig {
    let http_url = format!("http://127.0.0.1:{port}{MCP_PATH}");
    let exe = stdio_exe.display().to_string();
    let mut args: Vec<String> = Vec::new();
    if let Some(d) = config_dir {
        args.push("--config-dir".into());
        args.push(d.display().to_string());
    }
    let quoted: Vec<String> = std::iter::once(&exe)
        .chain(args.iter())
        .map(|a| format!("\"{a}\""))
        .collect();
    let desktop = serde_json::json!({
        "mcpServers": { "dailies": { "command": exe, "args": args } }
    });
    McpClientConfig {
        claude_code_stdio: format!(
            "claude mcp add --scope user dailies -- {}",
            quoted.join(" ")
        ),
        claude_code_http: format!(
            "claude mcp add --scope user --transport http dailies-http {http_url} --header \"Authorization: Bearer {token}\""
        ),
        claude_desktop_json: serde_json::to_string_pretty(&desktop).unwrap_or_default(),
        http_url,
        stdio_command: exe,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets() {
        let c = client_config(
            Path::new(r"C:\Program Files\Dailies\dailies-mcp-stdio.exe"),
            47811,
            "tok",
            None,
        );
        assert_eq!(c.http_url, "http://127.0.0.1:47811/mcp");
        assert_eq!(
            c.claude_code_stdio,
            r#"claude mcp add --scope user dailies -- "C:\Program Files\Dailies\dailies-mcp-stdio.exe""#
        );
        assert!(
            c.claude_code_http
                .ends_with("--header \"Authorization: Bearer tok\"")
        );
        let d: serde_json::Value = serde_json::from_str(&c.claude_desktop_json).unwrap();
        assert_eq!(
            d["mcpServers"]["dailies"]["command"],
            r"C:\Program Files\Dailies\dailies-mcp-stdio.exe"
        );
        assert_eq!(d["mcpServers"]["dailies"]["args"], serde_json::json!([]));
        let c = client_config(Path::new("/x/shim"), 1, "t", Some(Path::new("/cfg")));
        assert!(
            c.claude_code_stdio
                .ends_with(r#""/x/shim" "--config-dir" "/cfg""#)
        );
        assert!(!c.claude_code_stdio.contains("Bearer"));
    }
}
