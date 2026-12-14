import { invoke } from "@tauri-apps/api/core";
import { useEffect, useState } from "react";
import { inTauri } from "../api";

/** `mcp_config` (P8-T1): ready-to-paste client settings. */
interface McpConfig {
  httpUrl: string;
  stdioCommand: string;
  claudeCodeStdio: string;
  claudeCodeHttp: string;
  claudeDesktopJson: string;
  stdioFound: boolean;
}

function CopyButton({ text, label }: { text: string; label: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <button
      onClick={() => {
        void navigator.clipboard.writeText(text).then(() => {
          setCopied(true);
          setTimeout(() => setCopied(false), 1500);
        });
      }}
    >
      {copied ? "Copied" : label}
    </button>
  );
}

/**
 * Connect Claude (P8-T1): copy the Claude Code command or the Claude Desktop config for
 * the stdio shim, or the HTTP command (which carries the token, so it is never shown).
 * Details: docs/mcp.md.
 */
export function Mcp() {
  const [cfg, setCfg] = useState<McpConfig | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!inTauri) return;
    invoke<McpConfig>("mcp_config").then(setCfg, (e: unknown) => setError(String(e)));
  }, []);

  return (
    <section>
      <h2>Connect Claude (MCP)</h2>
      {!inTauri && <p className="muted">Available in the app.</p>}
      {error && <p className="error">{error}</p>}
      {cfg && (
        <>
          <p className="muted">
            Agents get read-only access to your library: search, days, clips, transcripts and
            frames. Endpoint {cfg.httpUrl}; stdio shim {cfg.stdioCommand}
            {!cfg.stdioFound && " (not built yet: cargo build -p dailies-mcp-stdio)"}.
          </p>
          <div className="row">
            <CopyButton text={cfg.claudeCodeStdio} label="Copy Claude Code config" />
            <CopyButton text={cfg.claudeDesktopJson} label="Copy Claude Desktop config" />
            <CopyButton text={cfg.claudeCodeHttp} label="Copy HTTP command (contains your token)" />
          </div>
          <pre>{cfg.claudeCodeStdio}</pre>
        </>
      )}
    </section>
  );
}
