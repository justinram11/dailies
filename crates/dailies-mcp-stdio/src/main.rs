//! `dailies-mcp-stdio`: the stdio MCP shim (P8-T1) for clients that only speak stdio
//! (Claude Desktop, `claude mcp add … -- dailies-mcp-stdio`).
//!
//! ```text
//! dailies-mcp-stdio [--config-dir DIR] [--no-start] [--start-timeout SECS]
//! dailies-mcp-stdio [--config-dir DIR] --print-config
//! ```
//!
//! It is a transparent pipe: every JSON-RPC message read from stdin (one per line) is
//! POSTed to the running service's streamable-HTTP endpoint (`http://127.0.0.1:<port>/mcp`
//! from `service.json`, with the per-install bearer token from `api-token`, both in the
//! config dir), and every message in the answer (JSON or SSE) is written to stdout, one per
//! line. Requests run concurrently; stdout lines are never interleaved.
//!
//! If the service isn't running, the shim starts it the way the host registered itself in
//! `launch.json` (the app with `--hidden`, i.e. minimised to the tray), waits for
//! `/health`, and goes on. If the app quits mid-session, the next request starts it again.
//! Diagnostics go to stderr (MCP clients keep it in their logs); stdout carries protocol
//! messages only.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, RwLock, mpsc};

const SERVICE_INFO_FILE: &str = "service.json";
const LAUNCH_INFO_FILE: &str = "launch.json";
/// Environment override for the app to start (`--hidden` is passed to it).
const APP_ENV: &str = "DAILIES_APP";

fn usage() -> ! {
    eprintln!(
        "usage: dailies-mcp-stdio [--config-dir DIR] [--no-start] [--start-timeout SECS]\n       dailies-mcp-stdio [--config-dir DIR] --print-config"
    );
    std::process::exit(2);
}

macro_rules! log {
    ($($t:tt)*) => { eprintln!("dailies-mcp-stdio: {}", format!($($t)*)) };
}

struct Shim {
    config_dir: PathBuf,
    http: reqwest::Client,
    /// `(base url, token)` of the running service.
    target: RwLock<Option<(String, String)>>,
    /// Serialises (re)starts so concurrent requests start the app once.
    starting: Mutex<()>,
    auto_start: bool,
    start_timeout: Duration,
    /// The protocol version the client and server agreed on (`initialize`).
    protocol: RwLock<Option<String>>,
    out: mpsc::UnboundedSender<String>,
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let mut config_dir: Option<PathBuf> = None;
    let mut print_config = false;
    let mut auto_start = true;
    let mut start_timeout = Duration::from_secs(60);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config-dir" => config_dir = Some(args.next().unwrap_or_else(|| usage()).into()),
            "--print-config" => print_config = true,
            "--no-start" => auto_start = false,
            "--start-timeout" => {
                start_timeout = Duration::from_secs(
                    args.next()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or_else(|| usage()),
                )
            }
            "--version" => {
                println!("dailies-mcp-stdio {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            _ => usage(),
        }
    }
    let explicit_dir = config_dir.is_some();
    let config_dir = match config_dir {
        Some(d) => d,
        None => match dailies_core::config::default_config_dir() {
            Ok(d) => d,
            Err(e) => {
                log!("no config dir: {e}");
                std::process::exit(1);
            }
        },
    };
    if print_config {
        print_client_config(&config_dir, explicit_dir);
        return;
    }

    let http = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(3))
        .build()
        .expect("http client");
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let shim = Arc::new(Shim {
        config_dir,
        http,
        target: RwLock::new(None),
        starting: Mutex::new(()),
        auto_start,
        start_timeout,
        protocol: RwLock::new(None),
        out: tx,
    });
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = rx.recv().await {
            if stdout.write_all(line.as_bytes()).await.is_err()
                || stdout.write_all(b"\n").await.is_err()
                || stdout.flush().await.is_err()
            {
                break;
            }
        }
    });

    // Connect (or start the app) before the client's `initialize` is answered, so a
    // failure is reported once, clearly, instead of on every request.
    if let Err(e) = shim.connect(false).await {
        log!("{e}");
    }

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let line = line.trim().to_owned();
                if line.is_empty() {
                    continue;
                }
                let s = shim.clone();
                tasks.spawn(async move { s.forward(line).await });
            }
            Ok(None) => break,
            Err(e) => {
                log!("stdin: {e}");
                break;
            }
        }
        while tasks.try_join_next().is_some() {}
    }
    // stdin closed: let in-flight requests answer, then exit.
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    drop(shim);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
}

fn print_client_config(config_dir: &Path, explicit_dir: bool) {
    let cfg = dailies_core::Config::load_or_init(config_dir).unwrap_or_default();
    let token = match dailies_core::config::load_or_create_api_token(config_dir) {
        Ok(t) => t,
        Err(e) => {
            log!("{e}");
            std::process::exit(1);
        }
    };
    let port = read_service_port(config_dir).unwrap_or(cfg.service.http_port);
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("dailies-mcp-stdio"));
    let c = dailies_core::mcp_client::client_config(
        &exe,
        port,
        &token,
        explicit_dir.then_some(config_dir),
    );
    println!(
        "# Claude Code, stdio (recommended; the shim reads the token itself):\n{}\n\n# Claude Desktop (claude_desktop_config.json):\n{}\n\n# Claude Code, HTTP (contains your token, keep it private):\n{}",
        c.claude_code_stdio, c.claude_desktop_json, c.claude_code_http
    );
}

fn read_service_port(config_dir: &Path) -> Option<u16> {
    let v: Value =
        serde_json::from_slice(&std::fs::read(config_dir.join(SERVICE_INFO_FILE)).ok()?).ok()?;
    v["port"].as_u64().and_then(|p| u16::try_from(p).ok())
}

/// The JSON-RPC id of a request (`None` for notifications and responses).
fn request_id(msg: &Value) -> Option<Value> {
    if msg.get("method").is_some() {
        msg.get("id").cloned()
    } else {
        None
    }
}

fn error_response(id: Value, code: i64, message: impl Into<String>) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
        .to_string()
}

/// `Mcp-Name` source per method (SEP-2243, required from protocol 2026-07-28 on).
fn mcp_name(method: &str, params: Option<&Value>) -> Option<String> {
    let key = match method {
        "tools/call" | "prompts/get" => "name",
        "resources/read" | "resources/subscribe" | "resources/unsubscribe" => "uri",
        "tasks/get" | "tasks/update" | "tasks/cancel" => "taskId",
        _ => return None,
    };
    params?.get(key)?.as_str().map(str::to_owned)
}

/// Header-safe form of a value: as is when it is visible ASCII without surrounding blanks,
/// else `=?base64?…?=`.
fn header_value(v: &str) -> String {
    let plain = !v.is_empty()
        && !v.starts_with([' ', '\t'])
        && !v.ends_with([' ', '\t'])
        && v.bytes().all(|b| (0x20..0x7f).contains(&b));
    if plain || v.is_empty() {
        v.to_owned()
    } else {
        format!(
            "=?base64?{}?=",
            base64::engine::general_purpose::STANDARD.encode(v)
        )
    }
}

/// Messages carried by a streamable-HTTP response body: one JSON value, or SSE events
/// whose `data:` lines hold one JSON-RPC message each.
fn messages_in(content_type: &str, body: &str) -> Vec<String> {
    if content_type.starts_with("text/event-stream") {
        let mut out = Vec::new();
        let mut data = String::new();
        for line in body.lines().chain(std::iter::once("")) {
            if line.is_empty() {
                if !data.trim().is_empty()
                    && let Ok(v) = serde_json::from_str::<Value>(&data)
                {
                    out.push(v.to_string());
                }
                data.clear();
            } else if let Some(d) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(d.strip_prefix(' ').unwrap_or(d));
            }
        }
        out
    } else {
        match serde_json::from_str::<Value>(body) {
            Ok(Value::Array(a)) => a.into_iter().map(|v| v.to_string()).collect(),
            Ok(v) => vec![v.to_string()],
            Err(_) => Vec::new(),
        }
    }
}

impl Shim {
    fn emit(&self, line: String) {
        let _ = self.out.send(line);
    }

    /// Forward one client message and write the answer(s).
    async fn forward(&self, line: String) {
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                self.emit(error_response(
                    Value::Null,
                    -32700,
                    format!("parse error: {e}"),
                ));
                return;
            }
        };
        let id = request_id(&msg);
        let mut restarted = false;
        loop {
            match self.post(&msg, &line).await {
                Ok(()) => return,
                Err(PostError::Unreachable(e)) if !restarted => {
                    restarted = true;
                    log!("service unreachable ({e}); reconnecting");
                    if let Err(e) = self.connect(true).await {
                        log!("{e}");
                        if let Some(id) = id {
                            self.emit(error_response(id, -32603, e));
                        }
                        return;
                    }
                }
                Err(PostError::Unreachable(e) | PostError::Failed(e)) => {
                    log!("{e}");
                    if let Some(id) = id {
                        self.emit(error_response(id, -32603, format!("Dailies: {e}")));
                    }
                    return;
                }
            }
        }
    }

    async fn post(&self, msg: &Value, raw: &str) -> Result<(), PostError> {
        let Some((base, token)) = self.target.read().await.clone() else {
            return Err(PostError::Unreachable("not connected".into()));
        };
        let method = msg.get("method").and_then(Value::as_str);
        let mut req = self
            .http
            .post(format!("{base}{}", dailies_core::mcp_client::MCP_PATH))
            .bearer_auth(&token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .body(raw.to_owned());
        if let Some(m) = method {
            req = req.header("Mcp-Method", m);
            if let Some(n) = mcp_name(m, msg.get("params")) {
                req = req.header("Mcp-Name", header_value(&n));
            }
        }
        // The protocol version: the request's own (2026-07-28 per-request metadata), else
        // the one negotiated by `initialize` (never on `initialize` itself).
        let per_request = msg
            .pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let version = match per_request {
            Some(v) => Some(v),
            None if method == Some("initialize") => None,
            None => self.protocol.read().await.clone(),
        };
        if let Some(v) = version {
            req = req.header("MCP-Protocol-Version", v);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| PostError::Unreachable(e.to_string()))?;
        let status = resp.status();
        let ctype = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let body = resp
            .text()
            .await
            .map_err(|e| PostError::Unreachable(e.to_string()))?;
        if status == reqwest::StatusCode::UNAUTHORIZED {
            // The token changed (or this is another program on the port): look again.
            *self.target.write().await = None;
            return Err(PostError::Unreachable("401 unauthorized".into()));
        }
        let msgs = messages_in(&ctype, &body);
        if msgs.is_empty() {
            if status.is_success() {
                return Ok(()); // 202 for notifications
            }
            return Err(PostError::Failed(format!(
                "HTTP {}: {}",
                status.as_u16(),
                body.trim()
            )));
        }
        for m in msgs {
            if method == Some("initialize")
                && let Ok(v) = serde_json::from_str::<Value>(&m)
                && let Some(p) = v.pointer("/result/protocolVersion").and_then(Value::as_str)
            {
                *self.protocol.write().await = Some(p.to_owned());
            }
            self.emit(m);
        }
        Ok(())
    }

    /// Find the running service (`service.json` + `/health`), starting it if allowed.
    /// `retry`: called after a failure, so a target that looked fine is checked again.
    async fn connect(&self, retry: bool) -> Result<(), String> {
        let _guard = self.starting.lock().await;
        if !retry && self.target.read().await.is_some() {
            return Ok(());
        }
        if let Some(t) = self.probe().await {
            *self.target.write().await = Some(t);
            return Ok(());
        }
        *self.target.write().await = None;
        if !self.auto_start {
            return Err(
                "Dailies is not running (start the app, or drop --no-start to let this shim start it)"
                    .into(),
            );
        }
        let (exe, args) = self.launcher()?;
        log!(
            "Dailies is not running; starting {} {}",
            exe.display(),
            args.join(" ")
        );
        spawn_detached(&exe, &args)
            .map_err(|e| format!("could not start {}: {e}", exe.display()))?;
        let deadline = Instant::now() + self.start_timeout;
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if let Some(t) = self.probe().await {
                log!("connected to {}", t.0);
                *self.target.write().await = Some(t);
                return Ok(());
            }
        }
        Err(format!(
            "started {} but the Dailies service did not answer within {} s",
            exe.display(),
            self.start_timeout.as_secs()
        ))
    }

    /// `(base url, token)` if `service.json` names a port whose `/health` accepts the token.
    async fn probe(&self) -> Option<(String, String)> {
        let port = read_service_port(&self.config_dir)?;
        let token =
            std::fs::read_to_string(self.config_dir.join(dailies_core::config::API_TOKEN_FILE))
                .ok()?
                .trim()
                .to_owned();
        let base = format!("http://127.0.0.1:{port}");
        let r = self
            .http
            .get(format!("{base}/health"))
            .bearer_auth(&token)
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .ok()?;
        r.status().is_success().then_some((base, token))
    }

    /// How to start the service: `$DAILIES_APP`, else `launch.json` (written by the app or
    /// `dailiesd` when they run), else the app next to this shim (installed layout).
    fn launcher(&self) -> Result<(PathBuf, Vec<String>), String> {
        if let Some(app) = std::env::var_os(APP_ENV).filter(|v| !v.is_empty()) {
            return Ok((PathBuf::from(app), vec!["--hidden".into()]));
        }
        if let Ok(bytes) = std::fs::read(self.config_dir.join(LAUNCH_INFO_FILE))
            && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
            && let Some(exe) = v["exe"].as_str()
            && Path::new(exe).is_file()
        {
            let args = v["args"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|s| s.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            return Ok((PathBuf::from(exe), args));
        }
        if let Ok(me) = std::env::current_exe()
            && let Some(dir) = me.parent()
        {
            for name in ["dailies", "Dailies"] {
                let p = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
                if p.is_file() {
                    return Ok((p, vec!["--hidden".into()]));
                }
            }
        }
        Err(format!(
            "Dailies is not running and this shim doesn't know how to start it: open the Dailies app once (it records itself in {}), or set {APP_ENV} to the app's path",
            self.config_dir.join(LAUNCH_INFO_FILE).display()
        ))
    }
}

/// Start the app so that it outlives this shim and the client that started the shim: no
/// inherited stdio (stdout is the MCP channel), its own process group, and on Windows out of
/// the client's job object when the job allows it (a client that kills its job on exit
/// would otherwise take the tray app down with it).
fn spawn_detached(exe: &Path, args: &[String]) -> std::io::Result<()> {
    let command = || {
        let mut cmd = std::process::Command::new(exe);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        match command()
            .creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
        {
            Ok(_) => Ok(()),
            // The job doesn't allow breakaway: start inside it.
            Err(_) => command().creation_flags(flags).spawn().map(drop),
        }
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::process::CommandExt;
        command().process_group(0).spawn().map(drop)
    }
}

enum PostError {
    /// Connection refused / reset, or the token was refused: worth reconnecting.
    Unreachable(String),
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_and_json_bodies() {
        let sse = "id: 1\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\nretry: 3000\ndata: {\"jsonrpc\":\"2.0\",\ndata: \"id\":2,\"result\":{}}\n\n";
        let m = messages_in("text/event-stream", sse);
        assert_eq!(m.len(), 2);
        assert!(m[1].contains("\"id\":2"));
        assert_eq!(
            messages_in(
                "application/json",
                "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}"
            ),
            vec!["{\"id\":1,\"jsonrpc\":\"2.0\",\"result\":{}}".to_owned()]
                .into_iter()
                .map(|s| serde_json::from_str::<Value>(&s).unwrap().to_string())
                .collect::<Vec<_>>()
        );
        assert!(messages_in("application/json", "").is_empty());
    }

    #[test]
    fn headers() {
        let p = json!({"name": "search", "uri": "dailies://day/2026-11-24"});
        assert_eq!(mcp_name("tools/call", Some(&p)).as_deref(), Some("search"));
        assert_eq!(
            mcp_name("resources/read", Some(&p)).as_deref(),
            Some("dailies://day/2026-11-24")
        );
        assert_eq!(mcp_name("tools/list", Some(&p)), None);
        assert_eq!(header_value("search"), "search");
        assert_eq!(header_value("café"), "=?base64?Y2Fmw6k=?=");
        assert_eq!(header_value(" x"), "=?base64?IHg=?=");
        assert_eq!(request_id(&json!({"id": 3, "method": "x"})), Some(json!(3)));
        assert_eq!(
            request_id(&json!({"method": "notifications/initialized"})),
            None
        );
        assert_eq!(request_id(&json!({"id": 3, "result": {}})), None);
    }
}
