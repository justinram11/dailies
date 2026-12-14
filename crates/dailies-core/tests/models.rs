//! P10-T1 model downloader against a local HTTP server (no internet): a fresh download is
//! verified and renamed into place, an interrupted one resumes with `Range`, a wrong hash
//! is refused and deleted, a present file isn't fetched again, an archive member is
//! extracted and verified; and the catalogue is sane (official sources, pinned revisions).

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use dailies_core::models::{self, DownloadError, ModelFile, Outcome};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Default)]
struct Server {
    /// Requests seen: the Range header (or "").
    ranges: Mutex<Vec<String>>,
    /// Close the connection after this many body bytes on the next request.
    cut_after: Mutex<Option<usize>>,
    requests: AtomicUsize,
}

async fn serve(body: Arc<Vec<u8>>) -> (String, Arc<Server>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Server::default());
    let st = state.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let st = st.clone();
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let mut req = Vec::new();
                loop {
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if req.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                st.requests.fetch_add(1, Ordering::SeqCst);
                let text = String::from_utf8_lossy(&req).to_ascii_lowercase();
                let range = text
                    .lines()
                    .find_map(|l| l.strip_prefix("range: bytes="))
                    .map(|r| r.trim().to_owned())
                    .unwrap_or_default();
                st.ranges.lock().unwrap().push(range.clone());
                let start: usize = range
                    .split('-')
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let slice = &body[start.min(body.len())..];
                let head = if range.is_empty() {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        slice.len()
                    )
                } else {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                        slice.len(),
                        start,
                        body.len() - 1,
                        body.len()
                    )
                };
                let _ = sock.write_all(head.as_bytes()).await;
                let cut = st.cut_after.lock().unwrap().take();
                let send = cut.map(|c| c.min(slice.len())).unwrap_or(slice.len());
                let _ = sock.write_all(&slice[..send]).await;
                let _ = sock.flush().await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (format!("http://{addr}/file"), state)
}

fn sha256(b: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn entry(path: &str, body: &[u8], member: Option<&str>, archive_len: Option<u64>) -> ModelFile {
    ModelFile {
        id: "test",
        group: "speech",
        path: leak(path.into()),
        url: "",
        archive_member: member.map(|m| leak(m.into())),
        download_bytes: archive_len,
        sha256: leak(sha256(body)),
        bytes: body.len() as u64,
        source: "test",
    }
}

fn body(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 % 251) as u8).collect()
}

static NO_CANCEL: AtomicBool = AtomicBool::new(false);

#[tokio::test]
async fn downloads_verifies_and_skips_when_present() {
    let dir = tempfile::tempdir().unwrap();
    let data = Arc::new(body(300_000));
    let (url, srv) = serve(data.clone()).await;
    let f = entry("whisper/m.bin", &data, None, None);
    let client = models::client();
    let seen = Mutex::new(Vec::new());
    let r = models::download_from(
        &client,
        dir.path(),
        &f,
        &url,
        &|p| seen.lock().unwrap().push(p),
        &NO_CANCEL,
    )
    .await
    .unwrap();
    assert_eq!(
        r,
        Outcome::Downloaded {
            fetched: 300_000,
            resumed_from: 0
        }
    );
    assert_eq!(
        std::fs::read(dir.path().join("whisper/m.bin")).unwrap(),
        *data
    );
    assert!(!models::part_path(dir.path(), &f).exists(), "no .part left");
    let last = *seen.lock().unwrap().last().unwrap();
    assert_eq!((last.done, last.total), (300_000, Some(300_000)));

    // Present with the right hash: no request at all.
    let before = srv.requests.load(Ordering::SeqCst);
    let r = models::download_from(&client, dir.path(), &f, &url, &|_| {}, &NO_CANCEL)
        .await
        .unwrap();
    assert_eq!(r, Outcome::Present);
    assert_eq!(srv.requests.load(Ordering::SeqCst), before);
}

#[tokio::test]
async fn interrupted_download_resumes_with_range() {
    let dir = tempfile::tempdir().unwrap();
    let data = Arc::new(body(500_000));
    let (url, srv) = serve(data.clone()).await;
    let f = entry("embed/e.gguf", &data, None, None);
    let client = models::client();
    *srv.cut_after.lock().unwrap() = Some(123_456);
    let e = models::download_from(&client, dir.path(), &f, &url, &|_| {}, &NO_CANCEL)
        .await
        .unwrap_err();
    assert!(matches!(e, DownloadError::Other(_)), "{e}");
    assert!(
        !dir.path().join("embed/e.gguf").exists(),
        "nothing in place before it's whole"
    );
    let part = models::part_path(dir.path(), &f);
    assert_eq!(std::fs::metadata(&part).unwrap().len(), 123_456);
    let st = models::status(dir.path());
    assert!(st.iter().all(|s| !s.present));

    let r = models::download_from(&client, dir.path(), &f, &url, &|_| {}, &NO_CANCEL)
        .await
        .unwrap();
    assert_eq!(
        r,
        Outcome::Downloaded {
            fetched: 500_000 - 123_456,
            resumed_from: 123_456
        }
    );
    assert_eq!(srv.ranges.lock().unwrap().last().unwrap(), "123456-");
    assert_eq!(
        std::fs::read(dir.path().join("embed/e.gguf")).unwrap(),
        *data
    );

    // Cancel keeps the partial file for later.
    let f2 = entry("embed/f.gguf", &data, None, None);
    let cancel = AtomicBool::new(true);
    let e = models::download_from(&client, dir.path(), &f2, &url, &|_| {}, &cancel)
        .await
        .unwrap_err();
    assert!(matches!(e, DownloadError::Cancelled));
}

#[tokio::test]
async fn wrong_hash_is_refused_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let data = Arc::new(body(50_000));
    let (url, _srv) = serve(data.clone()).await;
    let mut f = entry("vlm/x.gguf", &data, None, None);
    f.sha256 = leak("0".repeat(64));
    let e = models::download_from(&models::client(), dir.path(), &f, &url, &|_| {}, &NO_CANCEL)
        .await
        .unwrap_err();
    assert!(matches!(e, DownloadError::Checksum { .. }), "{e}");
    assert!(!dir.path().join("vlm/x.gguf").exists());
    assert!(
        !models::part_path(dir.path(), &f).exists(),
        "a bad file can't be resumed"
    );
}

#[tokio::test]
async fn archive_member_is_extracted_and_verified() {
    let dir = tempfile::tempdir().unwrap();
    // Build a zip with bsdtar (what the downloader extracts with).
    let src = dir.path().join("src");
    std::fs::create_dir_all(src.join("pack")).unwrap();
    let member = body(40_000);
    std::fs::write(src.join("pack/w600k_r50.onnx"), &member).unwrap();
    std::fs::write(src.join("pack/other.onnx"), b"other").unwrap();
    let zip = dir.path().join("buffalo.zip");
    let out = std::process::Command::new(models::tar_exe())
        .current_dir(&src)
        .args(["-a", "-cf"])
        .arg(&zip)
        .arg("pack")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let archive = Arc::new(std::fs::read(&zip).unwrap());
    let (url, _srv) = serve(archive.clone()).await;
    let models_dir = dir.path().join("models");
    let f = entry(
        "insightface/buffalo_l/w600k_r50.onnx",
        &member,
        Some("w600k_r50.onnx"),
        Some(archive.len() as u64),
    );
    let r = models::download_from(
        &models::client(),
        &models_dir,
        &f,
        &url,
        &|_| {},
        &NO_CANCEL,
    )
    .await
    .unwrap();
    assert!(matches!(r, Outcome::Downloaded { .. }));
    assert_eq!(
        std::fs::read(models_dir.join("insightface/buffalo_l/w600k_r50.onnx")).unwrap(),
        member
    );
    models::clean_archives(&models_dir);
    assert_eq!(count(&models_dir.join(".downloads")), 0);
}

fn count(d: &Path) -> usize {
    std::fs::read_dir(d).map(|r| r.count()).unwrap_or(0)
}

#[test]
fn catalogue_is_pinned_to_official_sources() {
    let cfg = dailies_core::Config::default();
    for f in models::catalog() {
        assert_eq!(f.sha256.len(), 64, "{}", f.id);
        assert!(f.bytes > 0);
        let url = models::url_of(f);
        assert!(
            url.starts_with("https://huggingface.co/")
                || url.starts_with("https://github.com/k2-fsa/sherpa-onnx/releases/download/")
                || url.starts_with("https://github.com/deepinsight/insightface/releases/download/"),
            "{url}"
        );
        if url.starts_with("https://huggingface.co/") {
            // Pinned to a commit, not a branch.
            let rev = url
                .split("/resolve/")
                .nth(1)
                .unwrap()
                .split('/')
                .next()
                .unwrap();
            assert_eq!(rev.len(), 40, "{url}");
        }
        assert!(models::GROUPS.iter().any(|g| g.id == f.group), "{}", f.id);
    }
    // The catalogue paths are the config defaults, so a downloaded model is used as is.
    let paths: Vec<&str> = models::catalog().iter().map(|f| f.path).collect();
    for p in [
        &cfg.audio.whisper_model,
        &cfg.audio.vad_model,
        &cfg.audio.segmentation_model,
        &cfg.audio.embedding_model,
        &cfg.faces.detector_model,
        &cfg.faces.recognizer_model,
        &cfg.vision.vlm_model,
        &cfg.vision.vlm_mmproj,
        &cfg.vision.text_model,
    ] {
        let p = p.to_str().unwrap().replace('\\', "/");
        assert!(paths.contains(&p.as_str()), "{p} not in the catalogue");
    }
    let (ids, unknown) = models::resolve_names(&[
        "whisper".into(),
        "ggml-large-v3-turbo.bin".into(),
        "w600k_r50.onnx".into(),
        "something-else.bin".into(),
    ]);
    assert_eq!(ids, ["whisper", "face-recognizer"]);
    assert_eq!(unknown, ["something-else.bin"]);
}

/// The real thing, small files only (`DAILIES_NET_TEST=1`): Silero VAD (0.6 MB) and the
/// pyannote segmentation model out of sherpa-onnx's tarball (~6 MB) from their official
/// release URLs, verified against the pinned hashes.
#[tokio::test]
async fn real_small_downloads_from_official_sources() {
    if std::env::var_os("DAILIES_NET_TEST").is_none() {
        eprintln!("set DAILIES_NET_TEST=1 to download from the internet");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let client = models::client();
    for id in ["vad", "segmentation"] {
        let f = models::file(id).unwrap();
        let r = models::download(&client, dir.path(), f, &|_| {}, &NO_CANCEL)
            .await
            .unwrap();
        eprintln!("{id}: {r:?}");
        assert!(dir.path().join(f.path).is_file());
    }
}
