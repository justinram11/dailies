# Dev setup (Windows first)

How to build Dailies from source and run its tests. Developed on Windows 11 with an AMD Radeon 8060S (96 GB of shared memory). Run `scripts/bootstrap.ps1` to install everything below; `scripts/bootstrap.sh` is an untested macOS stub (see [macos-build.md](macos-build.md)).

## Tool versions

| Tool | Version | Source / location |
|---|---|---|
| Visual Studio Build Tools 2022 (VCTools workload) | 17.14.45, MSVC 14.44.35207 | winget `Microsoft.VisualStudio.2022.BuildTools` |
| rustup / cargo / rustc | 1.29.3 / 1.100.0 / 1.100.0, `stable-x86_64-pc-windows-msvc` | winget `Rustlang.Rustup`, `%USERPROFILE%\.cargo\bin` |
| Node.js | 26.13.0 | already installed |
| pnpm | 12.23.0 | winget `pnpm.pnpm` |
| ExifTool | 13.64 | winget `OliverBetz.ExifTool`, `%LOCALAPPDATA%\Programs\ExifTool\ExifTool.exe` |
| rclone | 1.76.0 | winget `Rclone.Rclone` |
| FFmpeg / ffprobe | 9.0.2 (Gyan full build, has `h264_amf`/`hevc_amf`/`av1_amf`) | winget `Gyan.FFmpeg` |
| WebView2 runtime | 158.0.4370.33 | ships with Windows 11 |
| llama.cpp | b12686 (`1.0.0-dev`, commit 82dd970), Vulkan x64 | GitHub release zip → `%USERPROFILE%\dailies-tools\llama.cpp-b12686-vulkan\` |
| whisper.cpp (CPU) | v1.9.6 (release `b5907`), official CPU x64 build | GitHub release zip → `%USERPROFILE%\dailies-tools\whisper.cpp-1.9.6-cpu\Release\` |
| whisper.cpp (Vulkan) | v1.9.6 source tag, built locally with `-DGGML_VULKAN=ON` (MSVC 14.44, VS 2022 generator) | `%USERPROFILE%\dailies-tools\whisper.cpp-1.9.6-vulkan\` (build tree: `dailies-tools\src\whisper.cpp-1.9.6\build-vk`) |
| sherpa-onnx (shared C API) | **2.0.3**, official `sherpa-onnx-v2.0.3-win-x64-shared-MD-Release-no-tts-lib.tar.bz2` (sha256 `ebf6e870716c0a733b73048acff8efdd7d45febad8c7f06723e028194f09f045`), bundles onnxruntime 1.28.2; `c-api.h` copied from the 2.0.3 Python wheel (the `-lib` archive has no headers) | GitHub `k2-fsa/sherpa-onnx` release → `%USERPROFILE%\dailies-tools\sherpa-onnx-v2.0.3-win-x64-shared\{lib,include}` (P4, D40) |
| Vulkan SDK | 1.4.363.0 (provides `glslc` for ggml-vulkan) | winget `KhronosGroup.VulkanSDK` → `C:\VulkanSDK\1.4.363.0`, sets `VULKAN_SDK` |

Model weights live outside the repo in `<library>\models\` (by default `%USERPROFILE%\DailiesLibrary\models\`). The app's first-run wizard downloads them, or use `dailiesd models download`.

## Checks

```
cargo --version            -> cargo 1.100.0
exiftool -ver              -> 13.64
rclone version             -> rclone v1.76.0
llama-server --version     -> version: 1.0.0-dev (build 12686, commit 82dd97047)
whisper-cli --help         -> usage: whisper-cli.exe [options] file0 file1 ...
whisper-cli (Vulkan build) -> ggml_vulkan: 0 = AMD Radeon(TM) 8060S Graphics ... | using Vulkan0 backend | Vulkan0 total size = 1623.92 MB
llama-cli --list-devices   -> Vulkan0: AMD Radeon(TM) 8060S Graphics (111227 MiB, 105666 MiB free)
```

GPU offload, from `llama-server -ngl 999 -lv 4`:

```
using device Vulkan0 (AMD Radeon(TM) 8060S Graphics) - 105666 MiB free
offloaded 33/33 layers to GPU
Vulkan0 model buffer size = 4861.28 MiB
mtmd_backends: using Vulkan0 backend
```

The `ExifTool`, `rclone` and `pnpm` winget installs modify PATH; open a new shell after bootstrapping. llama.cpp and whisper.cpp are not on PATH: P1-T6 (sidecar management) owns locating them.

## Gotchas found during setup

1. **Smart App Control** (Windows 11). When it is on, it intermittently blocks freshly built unsigned executables. The first `cargo build --release` of the Tauri spike failed with `could not execute process ... build_script_build (never executed) ... An Application Control policy has blocked this file. (os error 4551)`; the CodeIntegrity log shows event 3077/3118 "Smart App Control Block". A debug build of the same code then ran fine. Expect random build or launch failures of our own binaries (build scripts, test executables, the app itself, sidecars we compile). Options: turn Smart App Control off (Windows Security → App & browser control; on most builds it cannot be turned back on without a reset), or sign dev builds with a trusted cert. This also matters for shipping: an unsigned Dailies installer will be blocked on any PC with SAC on, so code signing (P10-T1) is not optional.
2. **No official Vulkan Windows build of whisper.cpp** (releases ship CPU, BLAS and CUDA builds; the zip also bundles `parakeet-cli.exe`). Build it from the source tag with the Vulkan SDK installed (`scripts/bootstrap.ps1` does this):
   ```
   $env:VULKAN_SDK='C:\VulkanSDK\1.4.363.0'; $env:Path="$env:VULKAN_SDK\Bin;$env:Path"
   cmake -S whisper.cpp-1.9.6 -B build-vk -G "Visual Studio 17 2022" -A x64 -DGGML_VULKAN=ON -DWHISPER_BUILD_TESTS=OFF
   cmake --build build-vk --config Release -j 16    # outputs build-vk\bin\Release\
   ```
   `cmake` comes with the VS Build Tools (`...\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe`). Dropping llama.cpp's `ggml-vulkan.dll` into the CPU build does not work. The first Vulkan run takes ~9 s longer while shaders compile.
3. **ffmpeg `drawtext` segfaults** in this build (no fontconfig config). Don't use it in pipelines; render labels elsewhere.
4. `curl -C -` resume plus two concurrent downloaders of the same file silently produced corrupt GGUFs. Always verify model files against the Hugging Face LFS sha256 (`/api/models/<repo>/tree/main` → `lfs.oid`). P10-T3's model downloader must hash-check.
5. Background processes started with `&` inside a short-lived Git Bash call may or may not survive; use a real background job.

## Test fixtures (Phase 2)

- **Synthetic fake card**: `crates/dailies-ingest/tests/fixtures/fake-card/` (checked in, ~140 KB) reproduces the Pocket 4 Pro card-layout quirks (`.Trashes`, orphan LRF/THM, AppleDouble files, Windows system folders, the camera index, a `DJI_002` rollover, unknown files, a slow-motion clip with its AAC, every colour-tag case). Rebuild with `bash scripts/make-fake-card.sh` (needs an ffmpeg with libx265 on PATH; the Gyan build has it). The ingest, service and `dailiesd` tests use it and need ExifTool + ffprobe; they skip without them.
- **Real card**: `DAILIES_FIXTURES=<copy of a camera card>` enables `cargo test -p dailies-ingest --test fixture_card -- --nocapture` (ingests the card into a temp library and prints a per-clip table) and the djmd checks in `--test golden`. The card copy is only ever read.
- **Import by hand**: `dailiesd ingest <folder-or-drive> [--verify-full] [--wait]` (uses the running app if it owns the library). `cargo run -p dailies-ingest --example djmd_dump -- <clip.MP4> [N]` prints the decoded `djmd` fields of the first N samples (`DJMD_RAW=3-2-10-1` prints raw bytes of chosen paths).

## Backup tests (Phase 9)

- `crates/dailies-backup/tests/` need **rclone** (winget `Rclone.Rclone`, found like any sidecar) plus ExifTool/ffprobe for the ingest-based ones; they skip without them. Remotes are local: an rclone `alias` to a temp folder (same code path as Drive), `memory` (stores the MD5 computed at upload, like Drive's `md5Checksum`), and `crypt` over a folder (a backend with no hashes, to prove nothing unverifiable is trusted). No Google account is involved.
- rclone treats a **single-letter remote name** as a Windows drive letter (`t:path` is `T:\path`): always use multi-letter remote names.
- A local/alias remote re-hashes the bytes on every listing (so a flipped byte is detected at once); Drive reports the MD5 stored at upload. Tests that need "the remote now holds other bytes" replace the file through the remote (memory backend) rather than editing it on disk.
- Real-card round trip: `DAILIES_FIXTURES=<copy of a camera card> cargo test -p dailies-backup --release --test roundtrip real_fixture -- --nocapture` (~70 s: ingest 8 s, upload+verify+audit 29 s at ~100 MB/s to the local disk, library backup 5 s, restore 26 s). The card copy is only read; the test checks its file list, sizes and mtimes are unchanged.
- In Windows PowerShell 5.1, don't run `scripts/ci.ps1` with `*>` redirection: native stderr becomes terminating errors under `$ErrorActionPreference = 'Stop'`. Pipe through `2>&1 | ForEach-Object { "$_" }` instead, or run it from Git Bash with `powershell.exe -File`.

## Phase 7 (search, M4)

- Default tests: `cargo test -p dailies-search` (keyword search, hybrid search with a fake bag-of-words embedder, latency with 3 200 synthetic scenes) and `cargo test -p dailies-service --lib hybrid` (the LLM rewrite against the fake OpenAI server: idle, busy, over budget, cached; never starting a local model).
- **Eval and latency with the real query models (opt-in):** make a library from your card copy once with the real VLM and keep it, `DAILIES_FIXTURES=… DAILIES_VLM_TEST=1 DAILIES_KEEP_VISION_LIB=<scratch dir> cargo test -p dailies-ai --test vision real_fixture -- --nocapture` (~4 min; copies the DB, vectors, frames and proxies, not originals), then `DAILIES_SEARCH_EVAL_LIBRARY=<that dir> cargo test -p dailies-service --release --test search_eval real_models -- --nocapture` (eval keyword-only vs hybrid on `crates/dailies-search/eval/example.toml` (replace it with queries about your own footage), then p50/p95 with 400 × 8 synthetic scenes added, including query embedding; `DAILIES_SEARCH_BENCH_CLIPS` changes the 400). The DB files are copied first; models are read from `~/DailiesLibrary/models` (read only).
- **Real LLM rewrite (opt-in, ~20 GB):** `DAILIES_VLM_TEST=1 cargo test -p dailies-service --release --test search_eval real_llm -- --nocapture` loads Qwen3.6-35B-A3B and times a few rewrites.
- `dailiesd --config-dir <dir> search-eval <queries.toml> [--library DIR] [--models DIR]` runs any query set on a library (a scratch config dir whose `library_root` points at the kept library works without touching the real one).

## Phase 5 (scenes, captions, embeddings, events)

- Runtime pieces: `llama-server.exe` from `dailies-tools\llama.cpp-b12686-vulkan\` (found like any sidecar) runs the VLM (`vlm/Qwen3.6-35B-A3B/Qwen3.6-35B-A3B-Q4_K_M.gguf` + `mmproj-Q8_0.gguf`, ~20.5 GB GPU) and, as a second process with `--embedding --pooling last`, the text embedder (`embed/Qwen3-Embedding-0.6B-Q8_0.gguf`); SigLIP 2 (`siglip2-base-patch16-224/`) runs in-process on ONNX Runtime, loaded at run time from the sherpa-onnx folder's `onnxruntime.dll` (D40/D50). All paths are under `[vision]` (relative to `[models] dir`). Without the VLM, `caption` and `day` don't apply; without both embedders, `embed` doesn't; `segment` and `keyframes` only need ffmpeg. `[vision] enabled = false` turns all five off. `models.llm_base_url` / `vision.embed_base_url` point at an already-running OpenAI-compatible server instead.
- Both llama-servers listen on `127.0.0.1:<free port>`, log to `<library>/logs/llama-server-{vlm,embed}.log`, start on first use and stop after `jobs.llm_idle_timeout_secs` (600) and at shutdown.
- Default tests never load the 20 GB VLM: `cargo test -p dailies-ai --test vision` (`fake_card_vision`, ~10 s) runs the stages on the fake card against a fake OpenAI-compatible server (`dailies_ai::fake`) and the real SigLIP model when installed; the round-trip tests use the same fake.
- **Real VLM on the fixture card (opt-in, ~5 min, ~30 GB):** `DAILIES_FIXTURES=<copy of a camera card> DAILIES_VLM_TEST=1 cargo test -p dailies-ai --test vision real_fixture -- --nocapture`. Prints scenes, per-stage job time, every caption, events, the day summary and top-5 text/image retrieval for a few queries. `DAILIES_CAPTIONS_OUT=<file.md>` writes the captions as a Markdown table; `DAILIES_VISION_COMPARE=1` also times one request per keyframe (+5 min).

## Phase 4 (audio, transcription, speakers)

- Runtime pieces, all found by `dailies-core::sidecar` (config `[sidecars]` overrides): `whisper-server.exe` from `dailies-tools\whisper.cpp-1.9.6-vulkan\` (the Vulkan folder sorts before `-cpu`), `sherpa-onnx-c-api.dll` + `onnxruntime.dll` from `dailies-tools\sherpa-onnx-v2.0.3-win-x64-shared\lib\` (`[sidecars] sherpa-onnx = "<dll>"` to override; any other version is refused). Models from `[models] dir` (default `<library>/models`): `whisper/ggml-large-v3-turbo.bin`, `sherpa/silero_vad.onnx`, `sherpa/sherpa-onnx-pyannote-segmentation-3-0/model.onnx`, `sherpa/3dspeaker_speech_eres2net_base_sv_zh-cn_3dspeaker_16k.onnx` (all configurable under `[audio]`). Without them `transcribe`/`diarize` simply don't apply (no jobs, D41); `audio` only needs ffmpeg.
- The whisper server listens on `127.0.0.1:<free port>` and logs to `<library>/logs/whisper-server.log`; it is started on the first transcription, restarted if it dies, stopped after `audio.whisper_idle_timeout_secs` (300) and at service shutdown.
- `cargo test -p dailies-ai --test audio -- --nocapture`: the fake card (tones, slow-mo AAC), the synthetic TTS conversation (mono, two mics with bleed, 4× slow-mo, silence) and, with `DAILIES_FIXTURES`, the real card with a per-clip table (setup, levels, speech, lines, speakers, timing). Uses the real models folder read-only (`~/DailiesLibrary/models`); skips without models, whisper-server or sherpa-onnx. ~45 s with the card.
- The TTS fixture (`crates/dailies-ai/tests/fixtures/tts-{a,b}.flac`, `tts-script.json`, 0.3 MB) is rebuilt with `powershell -File scripts\make-tts-conversation.ps1` (Windows SAPI voices David and Zira + ffmpeg).
- Voice linking (P4-T4, M5): `cargo test -p dailies-ai --test voice_links` (planted embeddings, no models, always runs) and `cargo test -p dailies-ai --test voices -- --nocapture` (five synthetic voices on 11 fake clips over two cards through transcribe → diarize → voices, ~20 s; with `DAILIES_FIXTURES` also the real card, ~10 s; `DAILIES_VOICE_MATRIX=1` prints the same-voice vs different-voice cosine table of both embedding models; `DAILIES_VOICE_EMBEDDING=sherpa/wespeaker_en_voxceleb_resnet34_LM.onnx` runs them with WeSpeaker). The voices (`crates/dailies-ai/tests/fixtures/voices/`, 35 utterances, 2 MB) are rebuilt with `powershell -File scripts\make-tts-voices.ps1` (SAPI David and Zira, OneCore Mark through WinRT, Zira +30 % and David −15 % in pitch via ffmpeg). `dailiesd voices list|members <cluster>|recluster|operator|name <cluster> <name>|enrol-operator <cluster> [<name>]|undo <audit_id>` works on the library in-process (app closed).
- sherpa-onnx gotchas: feed its VAD one 512-sample window per call (bigger chunks shift segment starts by seconds), and never feed it runs of digital zeros (it stays deaf for ~1 s afterwards). It prints "No speakers found in the audio samples" to stderr for silent input; harmless.

## Phase 3 (proxies, thumbnails, viewer)

- `cargo test -p dailies-media` runs the proxy and thumbnail stages on the fake card (AMF refuses 64×36 frames, so these take the software plans). With `DAILIES_FIXTURES`, `real_fixture_card_proxies` encodes the whole card into a temp library and prints per-clip timings (`-- --nocapture`); it copies the DJI LUTs from `~/DailiesLibrary/luts` (read only). `DAILIES_KEEP_PROXY_LIB=<dir>` keeps a copy of that temp library for manual runs.
- **Viewer self-test in the real webview:** point a scratch config at a library with proxies (`DAILIES_CONFIG_DIR` with `library_root`, `[service] http_port = 0`, `[ingest] auto_detect = false`) and run `DAILIES_SELFTEST_VIEWER=1 DAILIES_SELFTEST_EXIT=1 pnpm -C app tauri dev`. It checks seeking, the LUT shader against ffmpeg, LUT toggling and grid scrolling with 10k synthetic clips, writes `<library>/logs/selftest-viewer.json` and exits 0/3. Close any running Dailies first (single instance).
- **UI without Tauri:** `pnpm -C app dev` and open `http://127.0.0.1:1420/?synthetic=2000` — the API falls back to `app/src/mock.ts` (no media).

## Phase 10 (installer, models, maintenance, M7)

- **Installer:** `powershell -ExecutionPolicy Bypass -File scripts\build-installer.ps1` (fetches and verifies the sidecars into `app\src-tauri\sidecars\`, builds `dailiesd`/`dailies-mcp-stdio`, then the NSIS installer at `target\release\bundle\nsis\`; ~15 min, most of it NSIS compression). `scripts\fetch-sidecars.ps1` alone refreshes the sidecars (cache: `%LOCALAPPDATA%\dailies-build\cache`; versions/hashes in `scripts\sidecars.json`). The first Tauri bundle downloads NSIS and `nsis_tauri_utils.dll` from tauri-apps' GitHub (hash-checked by the Tauri CLI) into `%LOCALAPPDATA%\tauri`.
- **Try an installed build without touching your setup:** install with `Dailies_0.1.0_x64-setup.exe /S /D=<scratch>\install`, start it with `DAILIES_CONFIG_DIR=<scratch>\cfg` (a `config.toml` with `library_root`, `[service] http_port = 0`, `[ingest] auto_detect = false`), uninstall with `<scratch>\install\uninstall.exe /S`.
- **Models:** `dailiesd --config-dir <dir> models status|download <id>…|recommended|all` (always pass `--config-dir`: without it `dailiesd` uses the real config and creates the library tree). Real download test: `DAILIES_NET_TEST=1 cargo test -p dailies-core --test models real_small`.
- **Maintenance:** `dailiesd --config-dir <dir> reprocess [stages|<stage>]`, `integrity [--full]`, `diagnostics [--out DIR]` (app closed).
- **Performance (opt-in):** `DAILIES_PERF=1 cargo test --release -p dailies-service --test perf_db -- --nocapture` (a year of synthetic footage, ~15 s); `DAILIES_PERF=1 DAILIES_FIXTURES=… cargo test --release -p dailies-service --test perf_pipeline -- --nocapture` (fixture card through the whole service, ~80 s; add `DAILIES_VLM_TEST=1` for captions, ~4 min).
- **Agent editing (Phase 11):** `cargo test -p dailies-edit` (exports, renders, the Resolve bridge against a stand-in `DaVinciResolveScript` module in `crates/dailies-edit/tests/fake_resolve/`; Python on PATH for the bridge tests). Every export is also loaded back with OpenTimelineIO when its venv exists: `python -m venv target/otio-venv` then `target/otio-venv/Scripts/python -m pip install opentimelineio otio-fcpx-xml-adapter otio-cmx3600-adapter` (PyPI; the tests skip that check without it). With `DAILIES_FIXTURES`: the real card's timecode/frame-rate exports and a 4K render (`real_card_exports_and_render`) and the editing-signal measurements (`cargo test -p dailies-service --test editing real_fixture -- --nocapture`, real models read from `~/DailiesLibrary/models`, VLM off). The tests never contact the real DaVinci Resolve.
