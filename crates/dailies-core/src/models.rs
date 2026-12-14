//! Model weights: the catalogue of what each stage needs (official sources, pinned
//! revisions, sizes, SHA-256) and a resumable, checksum-verified downloader (P10-T1, used
//! by the first-run wizard, Settings → Models and restore's `modelsToDownload`).
//!
//! - Every file is pinned by **SHA-256**; Hugging Face files also by repo **revision**
//!   (a commit, not `main`), so a changed upload can't slip in. The hashes are Hugging
//!   Face's own LFS `oid`s where there is one, else computed from the files verified in
//!   P0-T4 (docs/findings/models.md).
//! - Downloads go to `<dest>.part` and resume with an HTTP `Range` request; the file is
//!   hashed once complete and renamed into place only when the hash matches. A mismatch
//!   deletes the partial file (docs/dev-setup.md gotcha 4: two concurrent `curl -C -`
//!   resumes once produced a corrupt GGUF).
//! - Archives (InsightFace `buffalo_l.zip`, sherpa-onnx's `.tar.bz2`) are downloaded the
//!   same way, then the one member needed is extracted with the OS's `tar` (bsdtar, which
//!   reads zip and bzip2 on Windows 10+ and macOS) and verified by its own hash.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;

/// A group of files that switches one feature on (the stages turn themselves on when
/// their files are present, D41).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelGroup {
    pub id: &'static str,
    pub label: &'static str,
    /// What the user gets.
    pub enables: &'static str,
    /// Pre-selected in the wizard.
    pub recommended: bool,
    pub licence: &'static str,
    /// Shown next to the group (e.g. a non-commercial licence).
    pub note: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelFile {
    pub id: &'static str,
    pub group: &'static str,
    /// Relative to the models dir; the same as the config defaults.
    pub path: &'static str,
    /// Official source.
    pub url: &'static str,
    /// When `url` is an archive: the member to extract.
    pub archive_member: Option<&'static str>,
    /// Size of what is downloaded (the archive, if any), if known.
    pub download_bytes: Option<u64>,
    pub sha256: &'static str,
    pub bytes: u64,
    /// Human description of the source ("Hugging Face ggml-org/… @ 52f9f9b").
    pub source: &'static str,
}

pub const GROUPS: &[ModelGroup] = &[
    ModelGroup {
        id: "speech",
        label: "Speech to text",
        enables: "Transcripts and search by what was said (Whisper large-v3-turbo + Silero VAD)",
        recommended: true,
        licence: "MIT",
        note: None,
    },
    ModelGroup {
        id: "speakers",
        label: "Speakers",
        enables: "Who spoke when, and voices recognised across clips (needs Speech)",
        recommended: true,
        licence: "MIT (pyannote segmentation), Apache-2.0 (3D-Speaker)",
        note: None,
    },
    ModelGroup {
        id: "faces",
        label: "Faces",
        enables: "Face groups and people (InsightFace SCRFD + ArcFace)",
        recommended: true,
        licence: "InsightFace buffalo_l: non-commercial research use only",
        note: Some(
            "These face models are licensed for non-commercial use only: fine for your own library, not for redistribution.",
        ),
    },
    ModelGroup {
        id: "visual",
        label: "Visual search",
        enables: "Search by what is visible (SigLIP 2 image and text embeddings)",
        recommended: true,
        licence: "Apache-2.0",
        note: None,
    },
    ModelGroup {
        id: "text",
        label: "Meaning search",
        enables: "Search captions and transcripts by meaning (Qwen3-Embedding 0.6B)",
        recommended: true,
        licence: "Apache-2.0",
        note: None,
    },
    ModelGroup {
        id: "vlm",
        label: "Scene captions and day summaries",
        enables: "Scene descriptions, events and day summaries (Qwen3.6-35B-A3B, ~21 GB of GPU memory while it runs)",
        recommended: false,
        licence: "Apache-2.0",
        note: Some("Large: 21 GB download, needs a GPU with ~24 GB of memory available."),
    },
];

pub const FILES: &[ModelFile] = &[
    ModelFile {
        id: "whisper",
        group: "speech",
        path: "whisper/ggml-large-v3-turbo.bin",
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-large-v3-turbo.bin",
        archive_member: None,
        download_bytes: Some(1_624_555_275),
        sha256: "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
        bytes: 1_624_555_275,
        source: "Hugging Face ggerganov/whisper.cpp @ 5359861",
    },
    ModelFile {
        id: "vad",
        group: "speech",
        path: "sherpa/silero_vad.onnx",
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx",
        archive_member: None,
        download_bytes: Some(643_854),
        sha256: "9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6",
        bytes: 643_854,
        source: "GitHub k2-fsa/sherpa-onnx release asr-models",
    },
    ModelFile {
        id: "segmentation",
        group: "speakers",
        path: "sherpa/sherpa-onnx-pyannote-segmentation-3-0/model.onnx",
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-segmentation-models/sherpa-onnx-pyannote-segmentation-3-0.tar.bz2",
        archive_member: Some("sherpa-onnx-pyannote-segmentation-3-0/model.onnx"),
        download_bytes: None,
        sha256: "220ad67ca923bef2fa91f2390c786097bf305bceb5e261d4af67b38e938e1079",
        bytes: 5_992_913,
        source: "GitHub k2-fsa/sherpa-onnx release speaker-segmentation-models",
    },
    ModelFile {
        id: "speaker-embedding",
        group: "speakers",
        path: "sherpa/3dspeaker_speech_eres2net_base_sv_zh-cn_3dspeaker_16k.onnx",
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/3dspeaker_speech_eres2net_base_sv_zh-cn_3dspeaker_16k.onnx",
        archive_member: None,
        download_bytes: Some(39_593_762),
        sha256: "f1ee61be04000b50392a63442e5dd9feaea7e81dddd494d3647cf1c3d88a1498",
        bytes: 39_593_762,
        source: "GitHub k2-fsa/sherpa-onnx release speaker-recongition-models",
    },
    ModelFile {
        id: "face-detector",
        group: "faces",
        path: "insightface/buffalo_l/det_10g.onnx",
        url: "https://github.com/deepinsight/insightface/releases/download/v0.7/buffalo_l.zip",
        archive_member: Some("det_10g.onnx"),
        download_bytes: None,
        sha256: "5838f7fe053675b1c7a08b633df49e7af5495cee0493c7dcf6697200b85b5b91",
        bytes: 16_923_827,
        source: "GitHub deepinsight/insightface release v0.7 (buffalo_l.zip)",
    },
    ModelFile {
        id: "face-recognizer",
        group: "faces",
        path: "insightface/buffalo_l/w600k_r50.onnx",
        url: "https://github.com/deepinsight/insightface/releases/download/v0.7/buffalo_l.zip",
        archive_member: Some("w600k_r50.onnx"),
        download_bytes: None,
        sha256: "4c06341c33c2ca1f86781dab0e829f88ad5b64be9fba56e56bc9ebdefc619e43",
        bytes: 174_383_860,
        source: "GitHub deepinsight/insightface release v0.7 (buffalo_l.zip)",
    },
    ModelFile {
        id: "siglip-vision",
        group: "visual",
        path: "siglip2-base-patch16-224/onnx/vision_model.onnx",
        url: "https://huggingface.co/onnx-community/siglip2-base-patch16-224-ONNX/resolve/ba1f3b0843f24bc5417d38e19c37b287d719b2f4/onnx/vision_model.onnx",
        archive_member: None,
        download_bytes: Some(371_807_752),
        sha256: "c0573e3f4140c3a7c4e9cc5912bd6b26a033b46a6a8e8af26cbea262b163bcad",
        bytes: 371_807_752,
        source: "Hugging Face onnx-community/siglip2-base-patch16-224-ONNX @ ba1f3b0",
    },
    ModelFile {
        id: "siglip-text",
        group: "visual",
        path: "siglip2-base-patch16-224/onnx/text_model.onnx",
        url: "https://huggingface.co/onnx-community/siglip2-base-patch16-224-ONNX/resolve/ba1f3b0843f24bc5417d38e19c37b287d719b2f4/onnx/text_model.onnx",
        archive_member: None,
        download_bytes: Some(1_129_469_657),
        sha256: "baf12d941beabafafb14f7b4adb38dc15be18681b964a84410ec53d9d65e6293",
        bytes: 1_129_469_657,
        source: "Hugging Face onnx-community/siglip2-base-patch16-224-ONNX @ ba1f3b0",
    },
    ModelFile {
        id: "siglip-tokenizer",
        group: "visual",
        path: "siglip2-base-patch16-224/tokenizer.json",
        url: "https://huggingface.co/onnx-community/siglip2-base-patch16-224-ONNX/resolve/ba1f3b0843f24bc5417d38e19c37b287d719b2f4/tokenizer.json",
        archive_member: None,
        download_bytes: Some(34_363_039),
        sha256: "cb9140fae3ac5122c972d37adf83e1248471a38147ad76f8215c8872c6fd8322",
        bytes: 34_363_039,
        source: "Hugging Face onnx-community/siglip2-base-patch16-224-ONNX @ ba1f3b0",
    },
    ModelFile {
        id: "text-embedding",
        group: "text",
        path: "embed/Qwen3-Embedding-0.6B-Q8_0.gguf",
        url: "https://huggingface.co/Qwen/Qwen3-Embedding-0.6B-GGUF/resolve/370f27d7550e0def9b39c1f16d3fbaa13aa67728/Qwen3-Embedding-0.6B-Q8_0.gguf",
        archive_member: None,
        download_bytes: Some(639_150_592),
        sha256: "06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439",
        bytes: 639_150_592,
        source: "Hugging Face Qwen/Qwen3-Embedding-0.6B-GGUF @ 370f27d",
    },
    ModelFile {
        id: "vlm",
        group: "vlm",
        path: "vlm/Qwen3.6-35B-A3B/Qwen3.6-35B-A3B-Q4_K_M.gguf",
        url: "https://huggingface.co/ggml-org/Qwen3.6-35B-A3B-GGUF/resolve/52f9f9b8052fb9c8b69bba4a95eda0f319ac3d2a/Qwen3.6-35B-A3B-Q4_K_M.gguf",
        archive_member: None,
        download_bytes: Some(20_542_732_576),
        sha256: "f4ffe03c9139e6a905a5d346f77d9fabdd179367c3280dfd005d1e75ca5ed8c8",
        bytes: 20_542_732_576,
        source: "Hugging Face ggml-org/Qwen3.6-35B-A3B-GGUF @ 52f9f9b",
    },
    ModelFile {
        id: "vlm-projector",
        group: "vlm",
        path: "vlm/Qwen3.6-35B-A3B/mmproj-Q8_0.gguf",
        url: "https://huggingface.co/ggml-org/Qwen3.6-35B-A3B-GGUF/resolve/52f9f9b8052fb9c8b69bba4a95eda0f319ac3d2a/mmproj-Qwen3.6-35B-A3B-Q8_0.gguf",
        archive_member: None,
        download_bytes: Some(614_194_304),
        sha256: "904cbf8c8e876220066ab3bf676c7efa40f3da372276fdaf8b01d2fb2a37a51d",
        bytes: 614_194_304,
        source: "Hugging Face ggml-org/Qwen3.6-35B-A3B-GGUF @ 52f9f9b",
    },
];

/// The URL a catalogue file is downloaded from.
pub fn url_of(f: &ModelFile) -> String {
    f.url.to_owned()
}

pub fn catalog() -> &'static [ModelFile] {
    FILES
}

pub fn file(id: &str) -> Option<&'static ModelFile> {
    FILES.iter().find(|f| f.id == id)
}

/// Catalogue ids for whatever a restored manifest lists: catalogue ids as is, older
/// manifests' file names matched by their last path part. Unknown names are returned
/// separately (they can't be downloaded automatically).
pub fn resolve_names(names: &[String]) -> (Vec<&'static str>, Vec<String>) {
    let mut ids = Vec::new();
    let mut unknown = Vec::new();
    for n in names {
        let hit = FILES
            .iter()
            .find(|f| f.id == n || f.path == n || f.path.rsplit('/').next() == Some(n.as_str()));
        match hit {
            Some(f) if !ids.contains(&f.id) => ids.push(f.id),
            Some(_) => {}
            None => unknown.push(n.clone()),
        }
    }
    (ids, unknown)
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileStatus {
    pub id: &'static str,
    pub group: &'static str,
    pub path: &'static str,
    pub bytes: u64,
    /// Bytes to download (the archive for archive members; shared by its members).
    pub download_bytes: Option<u64>,
    pub present: bool,
    /// Bytes of a partial download waiting to be resumed.
    pub partial_bytes: u64,
    pub source: &'static str,
}

/// What is on disk now (by size; the full hash is checked by [`download`]).
pub fn status(models_dir: &Path) -> Vec<FileStatus> {
    FILES
        .iter()
        .map(|f| {
            let dest = models_dir.join(f.path);
            let present = std::fs::metadata(&dest).is_ok_and(|m| m.len() == f.bytes);
            let partial_bytes = std::fs::metadata(part_path(models_dir, f))
                .map(|m| m.len())
                .unwrap_or(0);
            FileStatus {
                id: f.id,
                group: f.group,
                path: f.path,
                bytes: f.bytes,
                download_bytes: f.download_bytes,
                present,
                partial_bytes,
                source: f.source,
            }
        })
        .collect()
}

/// Where a file's download is kept while it runs (resumable).
pub fn part_path(models_dir: &Path, f: &ModelFile) -> PathBuf {
    match f.archive_member {
        // Archives are shared by their members: one partial file per URL.
        Some(_) => models_dir
            .join(".downloads")
            .join(format!("{}.part", archive_name(&url_of(f)))),
        None => {
            let mut p = models_dir.join(f.path).into_os_string();
            p.push(".part");
            PathBuf::from(p)
        }
    }
}

fn archive_name(url: &str) -> String {
    url.rsplit('/')
        .next()
        .unwrap_or("archive")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub done: u64,
    pub total: Option<u64>,
    /// Bytes this run actually fetched (the rest was resumed from a partial file).
    pub fetched: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", tag = "outcome")]
pub enum Outcome {
    /// Already on disk with the right hash.
    Present,
    Downloaded {
        fetched: u64,
        resumed_from: u64,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("cancelled (the partial download is kept and resumes next time)")]
    Cancelled,
    #[error("{path}: SHA-256 {got} does not match the expected {want}; the download was deleted")]
    Checksum {
        path: String,
        want: String,
        got: String,
    },
    #[error("HTTP {status} from {url}")]
    Http { status: u16, url: String },
    #[error("{0}")]
    Other(String),
}

impl From<std::io::Error> for DownloadError {
    fn from(e: std::io::Error) -> Self {
        DownloadError::Other(e.to_string())
    }
}
impl From<reqwest::Error> for DownloadError {
    fn from(e: reqwest::Error) -> Self {
        DownloadError::Other(format!("network: {e}"))
    }
}

/// HTTP client for model downloads (no credentials, generic user agent).
pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("Dailies/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()
        .expect("http client")
}

/// Download (or resume) one catalogue file into `models_dir` and verify it. A file
/// already present with the right hash is left alone.
pub async fn download(
    client: &reqwest::Client,
    models_dir: &Path,
    f: &ModelFile,
    progress: &(dyn Fn(Progress) + Send + Sync),
    cancel: &AtomicBool,
) -> Result<Outcome, DownloadError> {
    download_from(client, models_dir, f, &url_of(f), progress, cancel).await
}

/// [`download`] from another URL (tests use a local server).
pub async fn download_from(
    client: &reqwest::Client,
    models_dir: &Path,
    f: &ModelFile,
    url: &str,
    progress: &(dyn Fn(Progress) + Send + Sync),
    cancel: &AtomicBool,
) -> Result<Outcome, DownloadError> {
    let dest = models_dir.join(f.path);
    if std::fs::metadata(&dest).is_ok_and(|m| m.len() == f.bytes)
        && sha256_file(&dest).await? == f.sha256
    {
        return Ok(Outcome::Present);
    }
    let part = part_path(models_dir, f);
    if let Some(dir) = part.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let want_total = match f.archive_member {
        None => Some(f.bytes),
        Some(_) => f.download_bytes,
    };
    let (fetched, resumed_from) =
        fetch_resumable(client, url, &part, want_total, progress, cancel).await?;
    let file_to_check = match f.archive_member {
        None => part.clone(),
        Some(member) => extract_member(&part, member, models_dir).await?,
    };
    let got = sha256_file(&file_to_check).await?;
    if got != f.sha256 {
        let _ = std::fs::remove_file(&file_to_check);
        if f.archive_member.is_some() {
            // The archive itself may be fine (another member) but this member isn't: drop
            // the archive too, a resume can't fix it.
            let _ = std::fs::remove_file(&part);
        }
        return Err(DownloadError::Checksum {
            path: f.path.to_owned(),
            want: f.sha256.to_owned(),
            got,
        });
    }
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::rename(&file_to_check, &dest)?;
    tracing::info!(model = f.id, path = %dest.display(), fetched, resumed_from, "model verified");
    Ok(Outcome::Downloaded {
        fetched,
        resumed_from,
    })
}

/// Delete the shared archive downloads once nothing needs them (after a batch).
pub fn clean_archives(models_dir: &Path) {
    let dir = models_dir.join(".downloads");
    let needed: Vec<PathBuf> = FILES
        .iter()
        .filter(|f| f.archive_member.is_some())
        .filter(|f| !std::fs::metadata(models_dir.join(f.path)).is_ok_and(|m| m.len() == f.bytes))
        .map(|f| part_path(models_dir, f))
        .collect();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            if !needed.contains(&e.path()) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// GET `url` into `part`, continuing from its current length with `Range`. Returns
/// (bytes fetched now, bytes resumed from).
async fn fetch_resumable(
    client: &reqwest::Client,
    url: &str,
    part: &Path,
    want_total: Option<u64>,
    progress: &(dyn Fn(Progress) + Send + Sync),
    cancel: &AtomicBool,
) -> Result<(u64, u64), DownloadError> {
    use std::io::Write;
    let mut have = std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
    if want_total.is_some_and(|t| have > t) {
        std::fs::remove_file(part)?;
        have = 0;
    }
    if want_total == Some(have) && have > 0 {
        return Ok((0, have)); // complete from an earlier run; only the hash is left
    }
    let mut req = client.get(url);
    if have > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
    }
    let mut resp = req.send().await?;
    let status = resp.status().as_u16();
    let resumed_from = match status {
        206 => have,
        200 => 0,
        416 if have > 0 => return Ok((0, have)), // nothing left to send
        _ => {
            return Err(DownloadError::Http {
                status,
                url: url.to_owned(),
            });
        }
    };
    let total = resp
        .content_length()
        .map(|n| n + resumed_from)
        .or(want_total);
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(resumed_from > 0)
        .truncate(resumed_from == 0)
        .open(part)?;
    let mut done = resumed_from;
    let mut fetched = 0u64;
    let mut last = std::time::Instant::now();
    loop {
        if cancel.load(Ordering::SeqCst) {
            out.flush()?;
            return Err(DownloadError::Cancelled);
        }
        let chunk = match resp.chunk().await {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(e) => {
                out.flush()?;
                return Err(e.into());
            }
        };
        out.write_all(&chunk)?;
        done += chunk.len() as u64;
        fetched += chunk.len() as u64;
        if last.elapsed() >= std::time::Duration::from_millis(250) {
            last = std::time::Instant::now();
            progress(Progress {
                done,
                total,
                fetched,
            });
        }
    }
    out.sync_all()?;
    progress(Progress {
        done,
        total,
        fetched,
    });
    if let Some(t) = total
        && done != t
    {
        return Err(DownloadError::Other(format!(
            "connection ended after {done} of {t} bytes (resumes next time)"
        )));
    }
    Ok((fetched, resumed_from))
}

/// Extract `member` from the archive at `archive` (zip or tar.*) into a temp folder next
/// to the models and return its path. The archive is matched by file name, wherever it
/// sits inside the archive (InsightFace zips have no folder, sherpa tarballs have one).
async fn extract_member(
    archive: &Path,
    member: &str,
    models_dir: &Path,
) -> Result<PathBuf, DownloadError> {
    let work = models_dir
        .join(".downloads")
        .join(format!("x-{}", crate::fsutil::random_token()));
    std::fs::create_dir_all(&work)?;
    let out = tokio::process::Command::new(tar_exe())
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(&work)
        .output()
        .await
        .map_err(|e| DownloadError::Other(format!("tar: {e}")))?;
    if !out.status.success() {
        let _ = std::fs::remove_dir_all(&work);
        return Err(DownloadError::Other(format!(
            "could not unpack {}: {}",
            archive.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let name = member.rsplit('/').next().unwrap_or(member);
    let found = find_file(&work, member, name);
    let Some(found) = found else {
        let _ = std::fs::remove_dir_all(&work);
        return Err(DownloadError::Other(format!(
            "{member} is not in {}",
            archive.display()
        )));
    };
    let staged = models_dir.join(".downloads").join(format!(
        "{name}.{}.extracted",
        crate::fsutil::random_token()
    ));
    std::fs::rename(&found, &staged)?;
    let _ = std::fs::remove_dir_all(&work);
    Ok(staged)
}

fn find_file(dir: &Path, member: &str, name: &str) -> Option<PathBuf> {
    let exact = dir.join(member);
    if exact.is_file() {
        return Some(exact);
    }
    let rd = std::fs::read_dir(dir).ok()?;
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find_file(&p, member, name) {
                return Some(f);
            }
        } else if p.file_name().and_then(|n| n.to_str()) == Some(name) {
            return Some(p);
        }
    }
    None
}

/// The OS's bsdtar: `%SystemRoot%\System32\tar.exe` on Windows (not Git's GNU tar, which
/// can't read zip), `tar` elsewhere.
pub fn tar_exe() -> PathBuf {
    if cfg!(windows)
        && let Some(root) = std::env::var_os("SystemRoot")
    {
        let p = Path::new(&root).join("System32").join("tar.exe");
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from("tar")
}

/// SHA-256 of a file, lowercase hex (on a blocking thread).
pub async fn sha256_file(path: &Path) -> std::io::Result<String> {
    let p = path.to_owned();
    tokio::task::spawn_blocking(move || {
        use sha2::{Digest, Sha256};
        use std::io::Read;
        let mut f = std::fs::File::open(&p)?;
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 4 << 20];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
    })
    .await
    .map_err(std::io::Error::other)?
}
