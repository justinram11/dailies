//! Local HTTP on 127.0.0.1 (P1-T5): diagnostic API and the MCP endpoint (`/mcp`, P8-T1)
//! behind a bearer token, and media for the webview behind a query-string token (D24).
//!
//! Guards on every request: `Host` must name the loopback listener (DNS-rebinding guard),
//! and an `Origin`, if sent, must be one of the app's webview origins (`/mcp` refuses any
//! `Origin` at all). Logs carry the path only, never the query string (it holds the media
//! token).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use dailies_core::Library;
use dailies_jobs::{Scheduler, queue};
use tower::ServiceExt;
use tower_http::services::ServeFile;

pub struct HttpState {
    pub port: u16,
    pub api_token: String,
    pub media_token: String,
    pub allowed_origins: Vec<String>,
    pub library: Library,
    pub scheduler: Scheduler,
    pub ingest: crate::IngestHandle,
    pub backup: crate::BackupHandle,
    pub engine: dailies_search::Engine,
    /// Clip delete / restore (D78; never over MCP).
    pub trash: crate::trash::TrashCtx,
}

/// The MCP service nested at `/mcp` (stateless streamable HTTP, P8-T1).
pub type McpService = dailies_mcp::McpHttpService;

pub fn router(state: Arc<HttpState>, mcp: McpService) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/jobs", get(jobs))
        .route("/clips", get(clips))
        .route("/ingests", get(ingests))
        .route("/ingest", post(ingest))
        .route("/backup", get(backup_status).post(backup_run))
        .route("/storage", get(storage_status).post(storage_check))
        .route("/storage/eviction", post(storage_eviction))
        .route("/storage/threshold", post(storage_threshold))
        .route("/storage/rehydrate", post(storage_rehydrate))
        .route("/storage/keep", post(storage_keep))
        .route("/search", get(search_get).post(search_post))
        .route("/clips/deleted", get(clips_deleted))
        .route("/clips/delete-plan", post(clips_delete_plan))
        .route("/clips/delete", post(clips_delete))
        .route("/clips/restore", post(clips_restore))
        .nest_service(dailies_mcp::MCP_PATH, mcp)
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer,
        ));
    Router::new()
        .merge(api)
        .route("/media/{kind}/{name}", get(media))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            guard_host_origin,
        ))
        .layer(middleware::from_fn(access_log))
        .with_state(state)
}

/// Bind the listener: loopback only, always. `port` 0 picks a free port.
pub async fn bind_loopback(port: u16) -> std::io::Result<tokio::net::TcpListener> {
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
    debug_assert!(listener.local_addr()?.ip().is_loopback());
    Ok(listener)
}

/// Constant-time string comparison for tokens.
pub fn token_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The log line for a request: method and path, no query string.
pub fn log_target(req: &Request) -> String {
    format!("{} {}", req.method(), req.uri().path())
}

async fn access_log(req: Request, next: Next) -> Response {
    let target = log_target(&req);
    let t0 = Instant::now();
    let resp = next.run(req).await;
    tracing::debug!(target: "dailies::http", "{target} -> {} in {} ms", resp.status().as_u16(), t0.elapsed().as_millis());
    resp
}

fn host_allowed(headers: &HeaderMap, port: u16) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ]
    .contains(&host)
}

async fn guard_host_origin(State(st): State<Arc<HttpState>>, req: Request, next: Next) -> Response {
    if !host_allowed(req.headers(), st.port) {
        return (StatusCode::FORBIDDEN, "bad host").into_response();
    }
    if let Some(origin) = req.headers().get(header::ORIGIN) {
        let ok = origin
            .to_str()
            .map(|o| st.allowed_origins.iter().any(|a| a == o))
            .unwrap_or(false);
        if !ok {
            return (StatusCode::FORBIDDEN, "bad origin").into_response();
        }
    }
    next.run(req).await
}

async fn require_bearer(State(st): State<Arc<HttpState>>, req: Request, next: Next) -> Response {
    let ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| token_eq(t.trim(), &st.api_token));
    if !ok {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "unauthorized",
        )
            .into_response();
    }
    next.run(req).await
}

async fn backup_status(State(st): State<Arc<HttpState>>) -> Response {
    match st.backup.status().await {
        Ok(s) => axum::Json(s).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
}

/// Run an upload cycle and the library backup now (what `dailiesd backup now` asks for
/// when the app owns the library). Returns the cycle report.
async fn backup_run(State(st): State<Arc<HttpState>>) -> Response {
    match st.backup.run_once(true).await {
        Ok(r) => axum::Json(serde_json::json!({ "cycle": r })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
}

fn json_or_500<T: serde::Serialize>(r: anyhow::Result<T>) -> Response {
    match r {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
}

/// `GET /storage` (P9-T4/T6): free space, threshold, eviction on/off, what would be
/// evicted next, recent evictions/downloads, the last pass.
async fn storage_status(State(st): State<Arc<HttpState>>) -> Response {
    json_or_500(st.backup.status().await.map(|s| {
        serde_json::json!({
            "storage": s.storage,
            "lastEviction": s.last_eviction,
            "lastEvictionAt": s.last_eviction_at,
            "log": s.storage_log,
            "alerts": s.alerts,
        })
    }))
}

/// `POST /storage`: run the storage check now (and a pass, only if eviction is on).
async fn storage_check(State(st): State<Arc<HttpState>>) -> Response {
    json_or_500(st.backup.storage_tick().await)
}

#[derive(serde::Deserialize)]
struct EvictionBody {
    enabled: bool,
    #[serde(default)]
    confirm: bool,
}

/// `POST /storage/eviction {"enabled": true, "confirm": false}`: preview (or, with
/// `confirm`, switch on) eviction; `{"enabled": false}` switches it off at once.
async fn storage_eviction(
    State(st): State<Arc<HttpState>>,
    axum::Json(b): axum::Json<EvictionBody>,
) -> Response {
    json_or_500(st.backup.set_eviction(b.enabled, b.confirm).await)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThresholdBody {
    min_free_percent: f64,
    min_free_bytes: u64,
}

async fn storage_threshold(
    State(st): State<Arc<HttpState>>,
    axum::Json(b): axum::Json<ThresholdBody>,
) -> Response {
    json_or_500(
        st.backup
            .set_eviction_threshold(b.min_free_percent, b.min_free_bytes)
            .await,
    )
}

#[derive(serde::Deserialize)]
struct ClipsBody {
    clips: Vec<i64>,
    #[serde(default)]
    keep: bool,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteBody {
    clips: Vec<i64>,
    #[serde(default)]
    purge: bool,
    /// The typed phrase for clips that are the only copy (hard delete).
    #[serde(default)]
    confirm_unbacked: Option<String>,
}

/// `GET /clips/deleted` (D78): Recently deleted.
async fn clips_deleted(State(st): State<Arc<HttpState>>) -> Response {
    json_or_500(crate::trash::list_deleted(&st.trash).await)
}

/// `POST /clips/delete-plan {"clips": [..], "purge": bool}`: what a delete would do, with
/// the backup re-checked now for a hard delete.
async fn clips_delete_plan(
    State(st): State<Arc<HttpState>>,
    axum::Json(b): axum::Json<DeleteBody>,
) -> Response {
    json_or_500(crate::trash::plan(&st.trash, &b.clips, b.purge).await)
}

/// `POST /clips/delete {"clips": [..], "purge": bool, "confirmUnbacked": "delete 2 clips"}`.
/// Refused (409) when clips without a verified backup aren't confirmed.
async fn clips_delete(
    State(st): State<Arc<HttpState>>,
    axum::Json(b): axum::Json<DeleteBody>,
) -> Response {
    match crate::trash::delete(
        &st.trash,
        &b.clips,
        b.purge,
        b.confirm_unbacked.as_deref(),
        dailies_core::audit::Actor::Ui,
    )
    .await
    {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => (StatusCode::CONFLICT, format!("{e:#}")).into_response(),
    }
}

/// `POST /clips/restore {"clips": [..]}`: from Recently deleted, or from the backup.
async fn clips_restore(
    State(st): State<Arc<HttpState>>,
    axum::Json(b): axum::Json<DeleteBody>,
) -> Response {
    json_or_500(crate::trash::restore(&st.trash, &b.clips, dailies_core::audit::Actor::Ui).await)
}

/// `POST /storage/rehydrate {"clips": [..]}` (P9-T5): download the originals back.
async fn storage_rehydrate(
    State(st): State<Arc<HttpState>>,
    axum::Json(b): axum::Json<ClipsBody>,
) -> Response {
    json_or_500(st.backup.rehydrate(&b.clips).await)
}

/// `POST /storage/keep {"clips": [..], "keep": true}`: keep originals on this computer.
async fn storage_keep(
    State(st): State<Arc<HttpState>>,
    axum::Json(b): axum::Json<ClipsBody>,
) -> Response {
    json_or_500(st.backup.set_keep_local(&b.clips, b.keep).await)
}

#[derive(serde::Deserialize)]
struct SearchParams {
    q: String,
    limit: Option<usize>,
    offset: Option<usize>,
    sort: Option<dailies_search::Sort>,
    /// `1`/`true`: ask the LLM rewrite (used only when the model is loaded and idle).
    rewrite: Option<String>,
}

/// `GET /search?q=...&limit=&offset=&sort=relevance|newest|oldest` (P7-T2): moments as JSON.
/// The CLI and the MCP tools use this when the app owns the library.
async fn search_get(
    State(st): State<Arc<HttpState>>,
    axum::extract::Query(p): axum::extract::Query<SearchParams>,
) -> Response {
    let mut req = dailies_search::SearchRequest::new(p.q);
    req.limit = p.limit;
    req.offset = p.offset;
    req.sort = p.sort.unwrap_or_default();
    req.rewrite = matches!(p.rewrite.as_deref(), Some("1" | "true"));
    run_search(&st, req).await
}

/// `POST /search` with a full `SearchRequest` (structured filters, `today`).
async fn search_post(
    State(st): State<Arc<HttpState>>,
    axum::Json(req): axum::Json<dailies_search::SearchRequest>,
) -> Response {
    run_search(&st, req).await
}

async fn run_search(st: &HttpState, req: dailies_search::SearchRequest) -> Response {
    match st.engine.search(st.scheduler.db(), &req).await {
        Ok(r) => axum::Json(r).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    }
}

async fn health(State(st): State<Arc<HttpState>>) -> Response {
    let counts = queue::counts(st.scheduler.db()).await.unwrap_or_default();
    axum::Json(serde_json::json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "paused": st.scheduler.is_paused(),
        "jobs": counts,
    }))
    .into_response()
}

async fn jobs(State(st): State<Arc<HttpState>>) -> Response {
    match queue::list_jobs(st.scheduler.db(), 200).await {
        Ok(rows) => axum::Json(rows).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn clips(State(st): State<Arc<HttpState>>) -> Response {
    match crate::catalog::list_clips(st.scheduler.db(), 1000).await {
        Ok(rows) => axum::Json(rows).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn ingests(State(st): State<Arc<HttpState>>) -> Response {
    match crate::catalog::list_ingests(st.scheduler.db(), 100).await {
        Ok(rows) => axum::Json(rows).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct IngestBody {
    path: std::path::PathBuf,
    #[serde(default)]
    verify_full: bool,
    /// "Import anyway": clips deleted earlier come back (D78).
    #[serde(default)]
    include_deleted: bool,
    /// Return as soon as the import is queued instead of when it finishes.
    #[serde(default)]
    no_wait: bool,
}

/// Import a folder or volume (`dailiesd ingest`, scripts). Waits for the result unless
/// `noWait`.
async fn ingest(
    State(st): State<Arc<HttpState>>,
    axum::Json(b): axum::Json<IngestBody>,
) -> Response {
    use crate::IngestRequestError as E;
    let rx = match st
        .ingest
        .request_with(&b.path, b.verify_full, b.include_deleted)
    {
        Ok(rx) => rx,
        Err(e @ (E::NotAFolder(_) | E::NotMedia(_))) => {
            return (StatusCode::BAD_REQUEST, e.to_string()).into_response();
        }
        Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response(),
    };
    if b.no_wait {
        return (
            StatusCode::ACCEPTED,
            axum::Json(serde_json::json!({"queued": true})),
        )
            .into_response();
    }
    match rx.await {
        Ok(Ok(summary)) => axum::Json(summary).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "ingest worker stopped").into_response(),
    }
}

fn query_param<'a>(query: Option<&'a str>, key: &str) -> Option<&'a str> {
    query?
        .split('&')
        .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
}

/// `/media/faces/<track_id>.jpg` → that face track's cover crop.
async fn face_path(
    library: &Library,
    db: &dailies_core::Db,
    name: &str,
) -> Option<std::path::PathBuf> {
    let id: i64 = name.strip_suffix(".jpg")?.parse().ok()?;
    let rel: String = sqlx::query_scalar("SELECT best_thumb FROM face_tracks WHERE id = ?1")
        .bind(id)
        .fetch_optional(db.pool())
        .await
        .ok()??;
    library.join_relative(&rel).ok()
}

/// `/media/lrf/<clip_id>.mp4` → that clip's present LRF file.
async fn lrf_path(
    library: &Library,
    db: &dailies_core::Db,
    name: &str,
) -> Option<std::path::PathBuf> {
    let id: i64 = name.strip_suffix(".mp4")?.parse().ok()?;
    let rel: String = sqlx::query_scalar(
        "SELECT path FROM clip_files WHERE clip_id = ?1 AND role = 'lrf' AND local_state = 'present' LIMIT 1",
    )
    .bind(id)
    .fetch_optional(db.pool())
    .await
    .ok()??;
    library.join_relative(&rel).ok()
}

/// The file behind `/media/<kind>/<name>`: a library media folder by confined name, or
/// a face crop / LRF looked up by id. Errors carry their HTTP status.
pub(crate) async fn media_file(
    library: &Library,
    db: &dailies_core::Db,
    kind: &str,
    name: &str,
) -> Result<std::path::PathBuf, (StatusCode, &'static str)> {
    if kind == "faces" {
        // A face track's cover crop (P6): `frames/<clip>/faces/<track>.jpg`, looked up by
        // track id (frames/ is not a servable folder by path).
        face_path(library, db, name)
            .await
            .ok_or((StatusCode::NOT_FOUND, "no face"))
    } else if kind == "lrf" {
        // The camera's LRF, the instant proxy until the real one is encoded (P3-T1). It
        // lives with the originals, so it is looked up by clip id, never by path.
        lrf_path(library, db, name)
            .await
            .ok_or((StatusCode::NOT_FOUND, "no lrf"))
    } else {
        library
            .resolve_media(kind, name)
            .map_err(|_| (StatusCode::BAD_REQUEST, "bad path"))
    }
}

/// Serve a file with Range support and the media headers every media response carries.
pub(crate) async fn serve_media(path: std::path::PathBuf, kind: &str, req: Request) -> Response {
    // ServeFile's error type is Infallible; missing files become 404.
    let Ok(resp) = ServeFile::new(path).oneshot(req).await;
    let mut resp = resp.into_response();
    let served = resp.status().is_success();
    let h = resp.headers_mut();
    if kind == "lrf" && served {
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
    }
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    resp
}

async fn media(
    State(st): State<Arc<HttpState>>,
    Path((kind, name)): Path<(String, String)>,
    req: Request,
) -> Response {
    let token_ok =
        query_param(req.uri().query(), "token").is_some_and(|t| token_eq(t, &st.media_token));
    if !token_ok {
        return (StatusCode::UNAUTHORIZED, "bad token").into_response();
    }
    let path = match media_file(&st.library, st.scheduler.db(), &kind, &name).await {
        Ok(p) => p,
        Err(r) => return r.into_response(),
    };
    let origin = req.headers().get(header::ORIGIN).cloned();
    let mut resp = serve_media(path, &kind, req).await;
    let h = resp.headers_mut();
    // Exact-origin CORS so WebGL may read video frames (P0-T5); never '*'.
    if let Some(o) = origin {
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, o);
        h.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("Content-Range, Content-Length, Accept-Ranges"),
        );
    }
    h.insert(header::VARY, HeaderValue::from_static("Origin"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_compare() {
        assert!(token_eq("abc", "abc"));
        assert!(!token_eq("abc", "abd"));
        assert!(!token_eq("abc", "abcd"));
    }

    #[test]
    fn query_param_parsing() {
        assert_eq!(query_param(Some("token=x&a=b"), "token"), Some("x"));
        assert_eq!(query_param(Some("a=b&token=y"), "token"), Some("y"));
        assert_eq!(query_param(Some("tokenx=z"), "token"), None);
        assert_eq!(query_param(None, "token"), None);
    }

    #[test]
    fn log_line_has_no_query() {
        let req = Request::builder()
            .uri("/media/proxies/1.mp4?token=secret")
            .body(axum::body::Body::empty())
            .unwrap();
        let line = log_target(&req);
        assert_eq!(line, "GET /media/proxies/1.mp4");
        assert!(!line.contains("secret"));
    }
}
