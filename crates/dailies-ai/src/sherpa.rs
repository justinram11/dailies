//! sherpa-onnx through its C API (P4-T1 VAD, P4-T3 diarization and speaker embeddings),
//! loaded at run time from the official shared-library release (`sherpa-onnx-c-api.dll` +
//! `onnxruntime.dll`, located by [`dailies_core::sidecar::locate_sherpa_onnx`]).
//!
//! Why dynamic loading: the official release is a prebuilt library, so nothing C++ is
//! compiled with the app, and the version is pinned at run time ([`SUPPORTED_VERSION`]):
//! the C structs below are copied from that version's `c-api.h` and their layout changes
//! between releases, so any other version is refused rather than called with the wrong
//! layout. Everything runs on the CPU (D23).
//!
//! **One onnxruntime per process:** Phase 6 (faces, `ort`) must load this same
//! `onnxruntime.dll` (ort's `load-dynamic`), because Windows reuses an already-loaded DLL
//! of the same name.

use std::ffi::{CStr, CString, c_char};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context;

/// The sherpa-onnx release whose `c-api.h` the structs below were copied from.
pub const SUPPORTED_VERSION: &str = "2.0.3";
pub const SAMPLE_RATE: i32 = 16_000;

#[repr(C)]
#[derive(Clone, Copy)]
struct SileroVadModelConfig {
    model: *const c_char,
    threshold: f32,
    min_silence_duration: f32,
    min_speech_duration: f32,
    window_size: i32,
    max_speech_duration: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VadModelConfig {
    silero_vad: SileroVadModelConfig,
    sample_rate: i32,
    num_threads: i32,
    provider: *const c_char,
    debug: i32,
    /// `SherpaOnnxTenVadModelConfig`: same layout as the Silero one; unused (all zero).
    ten_vad: SileroVadModelConfig,
}

#[repr(C)]
struct SpeechSegment {
    start: i64,
    samples: *mut f32,
    n: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PyannoteModelConfig {
    model: *const c_char,
    window_shift_ratio: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SegmentationModelConfig {
    pyannote: PyannoteModelConfig,
    num_threads: i32,
    debug: i32,
    provider: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EmbeddingExtractorConfig {
    model: *const c_char,
    num_threads: i32,
    debug: i32,
    provider: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FastClusteringConfig {
    num_clusters: i32,
    threshold: f32,
    compute_confidence: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DiarizationConfig {
    segmentation: SegmentationModelConfig,
    embedding: EmbeddingExtractorConfig,
    clustering: FastClusteringConfig,
    min_duration_on: f32,
    min_duration_off: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DiarizationSegment {
    start: f32,
    end: f32,
    speaker: i32,
    confidence: f32,
}

type Opaque = std::ffi::c_void;

/// Resolved entry points.
struct Api {
    version: unsafe extern "C" fn() -> *const c_char,
    vad_create: unsafe extern "C" fn(*const VadModelConfig, f32) -> *const Opaque,
    vad_destroy: unsafe extern "C" fn(*const Opaque),
    vad_accept: unsafe extern "C" fn(*const Opaque, *const f32, i32),
    vad_empty: unsafe extern "C" fn(*const Opaque) -> i32,
    vad_front: unsafe extern "C" fn(*const Opaque) -> *const SpeechSegment,
    vad_pop: unsafe extern "C" fn(*const Opaque),
    vad_flush: unsafe extern "C" fn(*const Opaque),
    segment_destroy: unsafe extern "C" fn(*const SpeechSegment),
    sd_create: unsafe extern "C" fn(*const DiarizationConfig) -> *const Opaque,
    sd_destroy: unsafe extern "C" fn(*const Opaque),
    sd_process: unsafe extern "C" fn(*const Opaque, *const f32, i32) -> *const Opaque,
    sd_result_num_segments: unsafe extern "C" fn(*const Opaque) -> i32,
    sd_result_sorted: unsafe extern "C" fn(*const Opaque) -> *const DiarizationSegment,
    sd_segments_destroy: unsafe extern "C" fn(*const DiarizationSegment),
    sd_result_destroy: unsafe extern "C" fn(*const Opaque),
    emb_create: unsafe extern "C" fn(*const EmbeddingExtractorConfig) -> *const Opaque,
    emb_destroy: unsafe extern "C" fn(*const Opaque),
    emb_dim: unsafe extern "C" fn(*const Opaque) -> i32,
    emb_stream: unsafe extern "C" fn(*const Opaque) -> *const Opaque,
    emb_ready: unsafe extern "C" fn(*const Opaque, *const Opaque) -> i32,
    emb_compute: unsafe extern "C" fn(*const Opaque, *const Opaque) -> *const f32,
    emb_free: unsafe extern "C" fn(*const f32),
    stream_accept: unsafe extern "C" fn(*const Opaque, i32, *const f32, i32),
    stream_finished: unsafe extern "C" fn(*const Opaque),
    stream_destroy: unsafe extern "C" fn(*const Opaque),
}

/// A loaded sherpa-onnx library. Cheap to share; every call creates and frees its own
/// native objects, so it is safe to use from several threads.
pub struct Sherpa {
    api: Api,
    pub version: String,
    pub path: PathBuf,
    _lib: libloading::Library,
}

// SAFETY: the API is a table of plain C function pointers; native objects are created and
// destroyed within one call and never shared.
unsafe impl Send for Sherpa {}
unsafe impl Sync for Sherpa {}

fn open(path: &Path) -> Result<libloading::Library, libloading::Error> {
    #[cfg(windows)]
    {
        // Resolve onnxruntime.dll from the library's own folder, not the app's.
        const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x0000_0008;
        // SAFETY: loading a library runs its initialisers; this is the official
        // sherpa-onnx release located by the sidecar search.
        unsafe {
            libloading::os::windows::Library::load_with_flags(path, LOAD_WITH_ALTERED_SEARCH_PATH)
                .map(Into::into)
        }
    }
    #[cfg(not(windows))]
    // SAFETY: as above.
    unsafe {
        libloading::Library::new(path)
    }
}

static LOADED: Mutex<Vec<(PathBuf, Arc<Sherpa>)>> = Mutex::new(Vec::new());

impl Sherpa {
    /// Load (once per path) and check the version.
    pub fn load(path: &Path) -> anyhow::Result<Arc<Sherpa>> {
        let mut loaded = LOADED.lock().unwrap();
        if let Some((_, s)) = loaded.iter().find(|(p, _)| p == path) {
            return Ok(s.clone());
        }
        let lib = open(path).with_context(|| format!("loading {}", path.display()))?;
        macro_rules! sym {
            ($name:literal) => {
                // SAFETY: the symbol's signature is the one in c-api.h of SUPPORTED_VERSION,
                // checked below before any other call.
                unsafe {
                    *lib.get(concat!($name, "\0").as_bytes())
                        .with_context(|| format!("{} has no {}", path.display(), $name))?
                }
            };
        }
        let api = Api {
            version: sym!("SherpaOnnxGetVersionStr"),
            vad_create: sym!("SherpaOnnxCreateVoiceActivityDetector"),
            vad_destroy: sym!("SherpaOnnxDestroyVoiceActivityDetector"),
            vad_accept: sym!("SherpaOnnxVoiceActivityDetectorAcceptWaveform"),
            vad_empty: sym!("SherpaOnnxVoiceActivityDetectorEmpty"),
            vad_front: sym!("SherpaOnnxVoiceActivityDetectorFront"),
            vad_pop: sym!("SherpaOnnxVoiceActivityDetectorPop"),
            vad_flush: sym!("SherpaOnnxVoiceActivityDetectorFlush"),
            segment_destroy: sym!("SherpaOnnxDestroySpeechSegment"),
            sd_create: sym!("SherpaOnnxCreateOfflineSpeakerDiarization"),
            sd_destroy: sym!("SherpaOnnxDestroyOfflineSpeakerDiarization"),
            sd_process: sym!("SherpaOnnxOfflineSpeakerDiarizationProcess"),
            sd_result_num_segments: sym!("SherpaOnnxOfflineSpeakerDiarizationResultGetNumSegments"),
            sd_result_sorted: sym!("SherpaOnnxOfflineSpeakerDiarizationResultSortByStartTime"),
            sd_segments_destroy: sym!("SherpaOnnxOfflineSpeakerDiarizationDestroySegment"),
            sd_result_destroy: sym!("SherpaOnnxOfflineSpeakerDiarizationDestroyResult"),
            emb_create: sym!("SherpaOnnxCreateSpeakerEmbeddingExtractor"),
            emb_destroy: sym!("SherpaOnnxDestroySpeakerEmbeddingExtractor"),
            emb_dim: sym!("SherpaOnnxSpeakerEmbeddingExtractorDim"),
            emb_stream: sym!("SherpaOnnxSpeakerEmbeddingExtractorCreateStream"),
            emb_ready: sym!("SherpaOnnxSpeakerEmbeddingExtractorIsReady"),
            emb_compute: sym!("SherpaOnnxSpeakerEmbeddingExtractorComputeEmbedding"),
            emb_free: sym!("SherpaOnnxSpeakerEmbeddingExtractorDestroyEmbedding"),
            stream_accept: sym!("SherpaOnnxOnlineStreamAcceptWaveform"),
            stream_finished: sym!("SherpaOnnxOnlineStreamInputFinished"),
            stream_destroy: sym!("SherpaOnnxDestroyOnlineStream"),
        };
        // SAFETY: returns a static NUL-terminated string.
        let version = unsafe { CStr::from_ptr((api.version)()) }
            .to_string_lossy()
            .into_owned();
        anyhow::ensure!(
            version == SUPPORTED_VERSION,
            "sherpa-onnx {version} at {} is not the supported {SUPPORTED_VERSION} (its C structs differ between releases)",
            path.display()
        );
        let s = Arc::new(Sherpa {
            api,
            version,
            path: path.to_owned(),
            _lib: lib,
        });
        loaded.push((path.to_owned(), s.clone()));
        Ok(s)
    }

    /// Speech regions (seconds) of 16 kHz mono `samples`, by Silero VAD.
    pub fn vad(
        &self,
        model: &Path,
        p: &VadParams,
        samples: &[f32],
    ) -> anyhow::Result<Vec<(f64, f64)>> {
        let model_c = cstr(model)?;
        let provider = CString::new("cpu").unwrap();
        let silero = SileroVadModelConfig {
            model: model_c.as_ptr(),
            threshold: p.threshold,
            min_silence_duration: p.min_silence_s,
            min_speech_duration: p.min_speech_s,
            window_size: 512,
            max_speech_duration: p.max_speech_s,
        };
        let cfg = VadModelConfig {
            silero_vad: silero,
            sample_rate: SAMPLE_RATE,
            num_threads: 1,
            provider: provider.as_ptr(),
            debug: 0,
            ten_vad: SileroVadModelConfig {
                model: std::ptr::null(),
                threshold: 0.0,
                min_silence_duration: 0.0,
                min_speech_duration: 0.0,
                window_size: 0,
                max_speech_duration: 0.0,
            },
        };
        let a = &self.api;
        // SAFETY: cfg and its strings outlive the call; the detector is destroyed below.
        let vad = unsafe { (a.vad_create)(&cfg, 60.0) };
        anyhow::ensure!(
            !vad.is_null(),
            "sherpa-onnx could not load the VAD model {}",
            model.display()
        );
        let mut out = Vec::new();
        let drain = |out: &mut Vec<(f64, f64)>| {
            // SAFETY: vad is valid; each front segment is freed after reading.
            unsafe {
                while (a.vad_empty)(vad) == 0 {
                    let seg = (a.vad_front)(vad);
                    if !seg.is_null() {
                        let s = &*seg;
                        if s.start >= 0 {
                            let t0 = s.start as f64 / SAMPLE_RATE as f64;
                            out.push((t0, t0 + s.n as f64 / SAMPLE_RATE as f64));
                        }
                        (a.segment_destroy)(seg);
                    }
                    (a.vad_pop)(vad);
                }
            }
        };
        // One Silero window per call: with bigger chunks sherpa-onnx 2.0.3 reports segment
        // starts seconds late (measured on the TTS fixture: 1.73 s vs 1.09 s).
        for chunk in samples.chunks(512) {
            // SAFETY: chunk is a valid slice for the call.
            unsafe { (a.vad_accept)(vad, chunk.as_ptr(), chunk.len() as i32) };
            drain(&mut out);
        }
        // SAFETY: as above.
        unsafe { (a.vad_flush)(vad) };
        drain(&mut out);
        // SAFETY: created above, not used afterwards.
        unsafe { (a.vad_destroy)(vad) };
        out.sort_by(|x, y| x.0.total_cmp(&y.0));
        Ok(out)
    }

    /// Offline diarization of 16 kHz mono `samples`: turns with a cluster id per speaker.
    pub fn diarize(&self, p: &DiarizeParams, samples: &[f32]) -> anyhow::Result<Vec<Turn>> {
        let seg = cstr(&p.segmentation_model)?;
        let emb = cstr(&p.embedding_model)?;
        let provider = CString::new("cpu").unwrap();
        let cfg = DiarizationConfig {
            segmentation: SegmentationModelConfig {
                pyannote: PyannoteModelConfig {
                    model: seg.as_ptr(),
                    window_shift_ratio: 0.0,
                },
                num_threads: p.threads,
                debug: 0,
                provider: provider.as_ptr(),
            },
            embedding: EmbeddingExtractorConfig {
                model: emb.as_ptr(),
                num_threads: p.threads,
                debug: 0,
                provider: provider.as_ptr(),
            },
            clustering: FastClusteringConfig {
                num_clusters: p.num_speakers.unwrap_or(0),
                threshold: p.threshold,
                compute_confidence: 1,
            },
            min_duration_on: 0.3,
            min_duration_off: 0.5,
        };
        let a = &self.api;
        // SAFETY: cfg and strings outlive the call; destroyed below.
        let sd = unsafe { (a.sd_create)(&cfg) };
        anyhow::ensure!(
            !sd.is_null(),
            "sherpa-onnx could not load the diarization models"
        );
        // SAFETY: sd valid, samples valid for the call.
        let r = unsafe { (a.sd_process)(sd, samples.as_ptr(), samples.len() as i32) };
        let mut turns = Vec::new();
        if !r.is_null() {
            // SAFETY: r is a valid result; the segment array has n entries and is freed.
            unsafe {
                let n = (a.sd_result_num_segments)(r);
                let segs = (a.sd_result_sorted)(r);
                if !segs.is_null() {
                    for s in std::slice::from_raw_parts(segs, n.max(0) as usize) {
                        turns.push(Turn {
                            start: s.start as f64,
                            end: s.end as f64,
                            speaker: s.speaker,
                            conf: (s.confidence > -1.5).then_some(s.confidence as f64),
                        });
                    }
                    (a.sd_segments_destroy)(segs);
                }
                (a.sd_result_destroy)(r);
            }
        }
        // SAFETY: created above.
        unsafe { (a.sd_destroy)(sd) };
        Ok(turns)
    }

    /// A speaker embedding of 16 kHz mono `samples` (L2-normalised), or `None` if the audio
    /// is too short for the model.
    pub fn embed(&self, model: &Path, samples: &[f32]) -> anyhow::Result<Option<Vec<f32>>> {
        let m = cstr(model)?;
        let provider = CString::new("cpu").unwrap();
        let cfg = EmbeddingExtractorConfig {
            model: m.as_ptr(),
            num_threads: 4,
            debug: 0,
            provider: provider.as_ptr(),
        };
        let a = &self.api;
        // SAFETY: cfg outlives the call; destroyed below.
        let ex = unsafe { (a.emb_create)(&cfg) };
        anyhow::ensure!(
            !ex.is_null(),
            "sherpa-onnx could not load {}",
            model.display()
        );
        // SAFETY: ex valid; the stream and the vector are freed before returning.
        let v = unsafe {
            let dim = (a.emb_dim)(ex).max(0) as usize;
            let st = (a.emb_stream)(ex);
            (a.stream_accept)(st, SAMPLE_RATE, samples.as_ptr(), samples.len() as i32);
            (a.stream_finished)(st);
            let v = if (a.emb_ready)(ex, st) != 0 {
                let p = (a.emb_compute)(ex, st);
                if p.is_null() {
                    None
                } else {
                    let v = std::slice::from_raw_parts(p, dim).to_vec();
                    (a.emb_free)(p);
                    Some(v)
                }
            } else {
                None
            };
            (a.stream_destroy)(st);
            (a.emb_destroy)(ex);
            v
        };
        Ok(v.map(normalize))
    }
}

fn cstr(p: &Path) -> anyhow::Result<CString> {
    anyhow::ensure!(p.is_file(), "model file {} not found", p.display());
    Ok(CString::new(p.to_string_lossy().as_bytes())?)
}

pub fn normalize(mut v: Vec<f32>) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        for x in &mut v {
            *x /= n;
        }
    }
    v
}

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na * nb)
    }
}

#[derive(Debug, Clone)]
pub struct VadParams {
    pub threshold: f32,
    pub min_silence_s: f32,
    pub min_speech_s: f32,
    pub max_speech_s: f32,
}

impl Default for VadParams {
    fn default() -> Self {
        Self {
            threshold: 0.2,
            min_silence_s: 0.5,
            min_speech_s: 0.25,
            max_speech_s: 20.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DiarizeParams {
    pub segmentation_model: PathBuf,
    pub embedding_model: PathBuf,
    pub threshold: f32,
    pub num_speakers: Option<i32>,
    pub threads: i32,
}

/// One diarization turn (seconds of the input audio).
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    pub start: f64,
    pub end: f64,
    pub speaker: i32,
    pub conf: Option<f64>,
}
