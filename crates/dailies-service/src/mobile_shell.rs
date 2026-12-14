//! The phone app's shell (P12-T4): the PWA built by `pnpm -C app build` into
//! `app/dist-mobile/`, served under `/m/` by the phone listener ([`crate::mobile`]), behind
//! the same Tailscale identity check as the API.
//!
//! Release builds embed the files (so the app and `dailiesd` both serve them); debug builds
//! read them from disk, so a `vite build` shows up without recompiling. Without a build the
//! shell answers 503 with how to make one.

use axum::Router;
use axum::extract::Path;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "../../app/dist-mobile/"]
#[allow_missing = true]
struct Shell;

/// No inline script, nothing from another origin. Inline styles are allowed because the
/// sprite tiles pass their geometry as `style` custom properties.
pub const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
     img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'; worker-src 'self'; \
     manifest-src 'self'; object-src 'none'; base-uri 'none'; form-action 'none'; \
     frame-ancestors 'none'";

pub fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/", get(|| async { Redirect::to("/m/") }))
        .route("/m", get(|| async { Redirect::to("/m/") }))
        .route("/m/", get(|| async { file("index.html") }))
        .route(
            "/m/{*path}",
            get(|Path(p): Path<String>| async move { file(&p) }),
        )
}

/// Whether the shell is there (built and embedded, or on disk in a debug build).
pub fn built() -> bool {
    Shell::get("index.html").is_some()
}

fn file(path: &str) -> Response {
    // API and media paths that matched no route are plain 404s, never the shell.
    if path.starts_with("api/") || path.starts_with("media/") || path == "api" || path == "media" {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    // Debug builds read from disk: never anything outside the build folder.
    if path.split(['/', '\\']).any(|seg| seg == "..") || path.contains(':') {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let Some(f) = Shell::get(path) else {
        if !built() {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "the phone app is not built: run `pnpm -C app build`",
            )
                .into_response();
        }
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let mime = f.metadata.mimetype();
    let mime = if path.ends_with(".webmanifest") {
        "application/manifest+json"
    } else {
        mime
    };
    // Hashed bundles never change; everything else (index, manifest, service worker,
    // icons) is revalidated so an update reaches the phone on the next launch.
    let cache = if path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let mut resp = (StatusCode::OK, f.data.into_owned()).into_response();
    let h = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(mime) {
        h.insert(header::CONTENT_TYPE, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if mime.starts_with("text/html") {
        h.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP),
        );
        h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    }
    resp
}
