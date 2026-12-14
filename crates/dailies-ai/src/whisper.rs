//! whisper.cpp as a long-running local server (P4-T2, D23): `whisper-server` on
//! 127.0.0.1, started on first use by a [`Supervisor`] (health-checked, restarted if it
//! dies, stopped after `audio.whisper_idle_timeout_secs` idle to free GPU memory). Loading
//! large-v3-turbo takes ~1.6 s, which would dominate short clips if it were spawned per
//! clip (P0-T4).
//!
//! The server runs with DTW token timestamps (`-dtw <preset>`), which needs flash attention
//! off (`-nfa`): measured on 0016/0017, Whisper's own token timestamps were off by up to
//! 1.3 s while the DTW ones fell on the speech bursts. Whisper's built-in VAD is **not**
//! used: it clipped the last word of 0016 ("mini") and 0017 even with 500 ms padding and
//! broke word timestamps; the transcribe stage cuts speech regions itself (sherpa-onnx
//! Silero VAD) and sends each padded region on its own.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use dailies_core::sidecar::{Supervisor, SupervisorConfig};
use serde::Deserialize;

/// The DTW alignment-heads preset whisper.cpp knows for a ggml model file name
/// (`ggml-large-v3-turbo.bin` → `large.v3.turbo`), if any.
pub fn dtw_preset(model: &Path) -> Option<String> {
    let stem = model.file_stem()?.to_str()?;
    let name = stem.strip_prefix("ggml-").unwrap_or(stem);
    // Drop a quantisation suffix (`-q5_0`, `-q8_0`).
    let name = match name.rfind("-q") {
        Some(i)
            if name[i + 2..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit()) =>
        {
            &name[..i]
        }
        _ => name,
    };
    let preset = name.replace('-', ".");
    const KNOWN: &[&str] = &[
        "tiny",
        "tiny.en",
        "base",
        "base.en",
        "small",
        "small.en",
        "medium",
        "medium.en",
        "large.v1",
        "large.v2",
        "large.v3",
        "large.v3.turbo",
    ];
    KNOWN.contains(&preset.as_str()).then_some(preset)
}

pub struct ServerOptions {
    pub program: PathBuf,
    pub model: PathBuf,
    pub gpu: bool,
    pub threads: u32,
    pub idle_timeout: Option<Duration>,
    pub log_file: Option<PathBuf>,
}

/// The supervised whisper server and an HTTP client for it.
pub struct WhisperServer {
    sup: Arc<Supervisor>,
    http: reqwest::Client,
    pub model_name: String,
}

impl WhisperServer {
    /// Create the supervisor (needs a tokio runtime). Nothing starts until the first request.
    pub fn new(o: ServerOptions) -> Arc<Self> {
        let model = o.model.clone();
        let dtw = dtw_preset(&model);
        let gpu = o.gpu;
        let threads = o.threads;
        let args: dailies_core::sidecar::ArgsFn = Arc::new(move |port| {
            let mut a: Vec<OsString> = vec![
                "--host".into(),
                "127.0.0.1".into(),
                "--port".into(),
                port.to_string().into(),
                "-m".into(),
                model.clone().into(),
                "-t".into(),
                threads.to_string().into(),
                "-l".into(),
                "auto".into(),
                "-nlp".into(),
            ];
            if let Some(p) = &dtw {
                a.extend(["-dtw".into(), p.into(), "-nfa".into()]);
            }
            if !gpu {
                a.push("-ng".into());
            }
            a
        });
        let cfg = SupervisorConfig {
            name: "whisper-server".into(),
            program: o.program,
            args,
            envs: Vec::new(),
            health_path: "/health".into(),
            startup_timeout: Duration::from_secs(120),
            idle_timeout: o.idle_timeout,
            monitor_interval: Duration::from_secs(1),
            log_file: o.log_file,
        };
        Arc::new(Self {
            sup: Supervisor::new(cfg),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(900))
                .no_proxy()
                .build()
                .expect("http client"),
            model_name: o
                .model
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
        })
    }

    pub fn supervisor(&self) -> &Arc<Supervisor> {
        &self.sup
    }

    /// Transcribe one WAV (16 kHz mono s16). `language`: `auto` or a code.
    pub async fn transcribe(&self, wav: Vec<u8>, language: &str) -> anyhow::Result<WhisperResult> {
        let base = self.sup.ensure_running().await?;
        let form = reqwest::multipart::Form::new()
            .part(
                "file",
                reqwest::multipart::Part::bytes(wav)
                    .file_name("chunk.wav")
                    .mime_str("audio/wav")?,
            )
            .text("response_format", "verbose_json")
            .text("temperature", "0.0")
            .text("temperature_inc", "0.2")
            .text("language", language.to_owned())
            .text("vad", "false")
            .text("suppress_nst", "true")
            .text("no_language_probabilities", "true");
        let r = self
            .http
            .post(format!("{base}/inference"))
            .multipart(form)
            .send()
            .await
            .context("whisper-server request")?;
        self.sup.touch().await;
        let status = r.status();
        let body = r.text().await?;
        anyhow::ensure!(status.is_success(), "whisper-server: {status}: {body}");
        let res: WhisperResult = serde_json::from_str(&body)
            .with_context(|| format!("whisper-server returned {}", &body[..body.len().min(300)]))?;
        if let Some(e) = &res.error {
            anyhow::bail!("whisper-server: {e}");
        }
        Ok(res)
    }

    pub async fn stop(&self) {
        self.sup.stop().await;
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct WhisperResult {
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub detected_language: Option<String>,
    #[serde(default)]
    pub segments: Vec<WSegment>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct WSegment {
    pub start: f64,
    pub end: f64,
    pub text: String,
    #[serde(default)]
    pub words: Vec<WToken>,
    #[serde(default)]
    pub avg_logprob: f64,
    #[serde(default)]
    pub no_speech_prob: f64,
}

/// whisper.cpp calls these "words" but they are tokens (`" We"`, `"'ve"`, `","`).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct WToken {
    pub word: String,
    pub start: f64,
    pub end: f64,
    /// DTW time in centiseconds, −1 when DTW is off.
    #[serde(default = "minus_one")]
    pub t_dtw: f64,
    #[serde(default)]
    pub probability: f64,
}

fn minus_one() -> f64 {
    -1.0
}

/// 16-bit PCM mono WAV bytes from f32 samples.
pub fn wav_bytes(samples: &[f32], rate: u32) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut b = Vec::with_capacity(44 + data_len as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes()); // PCM
    b.extend_from_slice(&1u16.to_le_bytes()); // mono
    b.extend_from_slice(&rate.to_le_bytes());
    b.extend_from_slice(&(rate * 2).to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        b.extend_from_slice(&v.to_le_bytes());
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dtw_presets_from_file_names() {
        let p = |s: &str| dtw_preset(Path::new(s));
        assert_eq!(
            p("whisper/ggml-large-v3-turbo.bin").as_deref(),
            Some("large.v3.turbo")
        );
        assert_eq!(
            p("ggml-large-v3-turbo-q5_0.bin").as_deref(),
            Some("large.v3.turbo")
        );
        assert_eq!(p("ggml-base.en.bin").as_deref(), Some("base.en"));
        assert_eq!(p("my-finetune.bin"), None);
    }

    #[test]
    fn wav_header_is_valid() {
        let w = wav_bytes(&[0.0, 0.5, -1.0], 16_000);
        assert_eq!(&w[..4], b"RIFF");
        assert_eq!(w.len(), 44 + 6);
        assert_eq!(i16::from_le_bytes([w[46], w[47]]), 16384);
        assert_eq!(i16::from_le_bytes([w[48], w[49]]), -32767);
    }

    #[test]
    fn parses_server_json() {
        let j = r#"{"task":"transcribe","language":"english","duration":13.1,"text":" Alright.",
          "segments":[{"id":0,"text":" Alright.","start":0.56,"end":1.32,"tokens":[2798,13],
          "words":[{"word":" Alright","start":0.3,"end":0.53,"t_dtw":138,"probability":0.45}],
          "temperature":0.0,"avg_logprob":-0.37,"no_speech_prob":2.3e-12}],
          "detected_language":"english"}"#;
        let r: WhisperResult = serde_json::from_str(j).unwrap();
        assert_eq!(r.segments.len(), 1);
        assert_eq!(r.segments[0].words[0].t_dtw, 138.0);
        assert_eq!(r.detected_language.as_deref(), Some("english"));
    }
}
