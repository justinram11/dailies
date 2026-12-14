//! The phone app's listener (Phase 12, D79): a second loopback listener that
//! `tailscale serve` forwards the machine's tailnet HTTPS name to.
//!
//! - Only the phone routes live here: no `/mcp`, none of the desktop API. The desktop
//!   listener ([`crate::http`]) is never reachable from the tailnet.
//! - Every request must carry `Tailscale-User-Login` naming one of
//!   `[mobile] allowed_logins`. `tailscale serve` sets that header itself (a client's own
//!   copy is replaced); Funnel traffic has no identity and is refused. Media URLs need no
//!   token, so `<video src>` works as is.
//! - `Host` must be the machine's MagicDNS name (or loopback, for local checks). No CORS
//!   headers are sent: the PWA is same-origin, and other sites can't add the identity
//!   header without a preflight this listener never answers.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use dailies_core::config::MobileConfig;
use dailies_core::{Db, Library};

/// The header `tailscale serve` adds with the caller's tailnet login.
pub const LOGIN_HEADER: &str = "tailscale-user-login";

pub struct MobileState {
    pub port: u16,
    /// Accepted `Host` names besides loopback (lowercase, no trailing dot).
    pub hostnames: RwLock<Vec<String>>,
    /// Allowed logins, lowercase.
    pub allowed_logins: Vec<String>,
    pub config_dir: std::path::PathBuf,
    pub library: Library,
    pub db: Db,
    pub engine: dailies_search::Engine,
    pub looks: dailies_media::SharedLooks,
    /// Renders phone exports (P12-T3).
    pub editor: dailies_edit::Editor,
    /// Running phone exports, so `DELETE` can cancel them.
    pub running: std::sync::Mutex<std::collections::HashMap<i64, tokio::task::AbortHandle>>,
    pub retention_days: u32,
}

impl MobileState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: &MobileConfig,
        port: u16,
        config_dir: std::path::PathBuf,
        library: Library,
        db: Db,
        engine: dailies_search::Engine,
        looks: dailies_media::SharedLooks,
        editor: dailies_edit::Editor,
    ) -> Self {
        let host = normalize_host(&cfg.hostname);
        Self {
            port,
            hostnames: RwLock::new(if host.is_empty() { vec![] } else { vec![host] }),
            allowed_logins: cfg
                .allowed_logins
                .iter()
                .map(|l| l.trim().to_ascii_lowercase())
                .filter(|l| !l.is_empty())
                .collect(),
            config_dir,
            library,
            db,
            engine,
            looks,
            editor,
            running: Default::default(),
            retention_days: cfg.export_retention_days,
        }
    }

    /// The configured backup remote (empty = backup off), for the views' backup badges.
    pub(crate) fn remote(&self) -> String {
        dailies_core::Config::load_or_init(&self.config_dir)
            .map(|c| c.backup.rclone_remote)
            .unwrap_or_default()
    }
}

/// `PC.Tailnet.ts.net.` → `pc.tailnet.ts.net`.
pub fn normalize_host(h: &str) -> String {
    h.trim().trim_end_matches('.').to_ascii_lowercase()
}

pub fn router(state: Arc<MobileState>) -> Router {
    Router::new()
        .route("/m/api/me", get(me))
        .merge(crate::mobile_api::routes())
        .merge(crate::mobile_shell::routes())
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .layer(middleware::from_fn(access_log))
        .with_state(state)
}

async fn access_log(req: Request, next: Next) -> Response {
    let target = crate::http::log_target(&req);
    let t0 = std::time::Instant::now();
    let resp = next.run(req).await;
    tracing::debug!(target: "dailies::mobile", "{target} -> {} in {} ms", resp.status().as_u16(), t0.elapsed().as_millis());
    resp
}

/// The `Host` header names this listener: the tailnet name (any port, serve may keep
/// `:443`) or loopback with our port.
pub fn host_allowed(headers: &HeaderMap, port: u16, names: &[String]) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    if [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ]
    .contains(&host)
    {
        return true;
    }
    let bare = host.rsplit_once(':').map_or(host.as_str(), |(h, p)| {
        if p.chars().all(|c| c.is_ascii_digit()) {
            h
        } else {
            host.as_str()
        }
    });
    let bare = bare.trim_end_matches('.');
    names.iter().any(|n| n == bare)
}

/// The caller's tailnet login if it is allowed.
pub fn allowed_login(headers: &HeaderMap, allowed: &[String]) -> Option<String> {
    let mut values = headers.get_all(LOGIN_HEADER).iter();
    let v = values.next()?.to_str().ok()?.trim().to_ascii_lowercase();
    if values.next().is_some() || v.is_empty() {
        return None;
    }
    allowed.contains(&v).then_some(v)
}

/// The caller's login, put into request extensions by [`guard`].
#[derive(Clone)]
pub struct Login(pub String);

async fn guard(State(st): State<Arc<MobileState>>, mut req: Request, next: Next) -> Response {
    let names = st.hostnames.read().unwrap().clone();
    if !host_allowed(req.headers(), st.port, &names) {
        return (StatusCode::FORBIDDEN, "bad host").into_response();
    }
    let Some(login) = allowed_login(req.headers(), &st.allowed_logins) else {
        return (
            StatusCode::FORBIDDEN,
            "not an allowed Tailscale login (open this through `tailscale serve`, and add your login under Phone access)",
        )
            .into_response();
    };
    req.extensions_mut().insert(Login(login));
    next.run(req).await
}

async fn me(axum::Extension(Login(login)): axum::Extension<Login>) -> Response {
    axum::Json(serde_json::json!({
        "login": login,
        "version": env!("CARGO_PKG_VERSION"),
    }))
    .into_response()
}

/// This machine's MagicDNS name from `tailscale status --json` (`Self.DNSName`), if
/// Tailscale is installed and logged in.
pub async fn tailscale_dns_name() -> Option<String> {
    let mut candidates = vec![std::path::PathBuf::from("tailscale")];
    if cfg!(windows) {
        candidates.push(r"C:\Program Files\Tailscale\tailscale.exe".into());
    } else if cfg!(target_os = "macos") {
        candidates.push("/Applications/Tailscale.app/Contents/MacOS/Tailscale".into());
    }
    for exe in candidates {
        let mut cmd = tokio::process::Command::new(&exe);
        cmd.args(["status", "--json"])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        dailies_core::sidecar::no_console_window(&mut cmd);
        let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(5), cmd.output()).await else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
        let name = normalize_host(v["Self"]["DNSName"].as_str()?);
        return (!name.is_empty()).then_some(name);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn h(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.append(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        m
    }

    #[test]
    fn hosts() {
        let names = vec!["pc.tail1.ts.net".to_owned()];
        for ok in [
            "pc.tail1.ts.net",
            "PC.tail1.ts.net",
            "pc.tail1.ts.net:443",
            "pc.tail1.ts.net.",
            "127.0.0.1:8787",
            "localhost:8787",
        ] {
            assert!(host_allowed(&h(&[("host", ok)]), 8787, &names), "{ok}");
        }
        for bad in [
            "evil.example",
            "pc.tail1.ts.net.evil.example",
            "127.0.0.1:9999",
            "other.tail1.ts.net",
        ] {
            assert!(!host_allowed(&h(&[("host", bad)]), 8787, &names), "{bad}");
        }
        assert!(!host_allowed(&HeaderMap::new(), 8787, &names));
    }

    #[test]
    fn logins() {
        let allowed = vec!["me@example.com".to_owned()];
        assert_eq!(
            allowed_login(&h(&[(LOGIN_HEADER, "Me@Example.com")]), &allowed).as_deref(),
            Some("me@example.com")
        );
        assert!(allowed_login(&h(&[(LOGIN_HEADER, "you@example.com")]), &allowed).is_none());
        assert!(allowed_login(&HeaderMap::new(), &allowed).is_none());
        assert!(allowed_login(&h(&[(LOGIN_HEADER, "")]), &allowed).is_none());
        // Two values (a forged one plus serve's): refused.
        assert!(
            allowed_login(
                &h(&[
                    (LOGIN_HEADER, "me@example.com"),
                    (LOGIN_HEADER, "me@example.com")
                ]),
                &allowed
            )
            .is_none()
        );
        assert!(allowed_login(&h(&[(LOGIN_HEADER, "me@example.com")]), &[]).is_none());
    }
}
