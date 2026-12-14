# Building Dailies on macOS

**Status: not built or run on a Mac yet.** Everything below is written from the Windows
build and the code's macOS paths; none of it has been verified on Apple silicon. The
checklist at the end is what has to be true before macOS is supported. Help is welcome.

## What is already portable in the code

| Area | macOS behaviour in the code | Verified? |
|---|---|---|
| Volume detection (D26) | Polls `/Volumes/*` every `ingest.poll_secs` (2 s); a card or the camera over USB appears there; decided by content. FSEvents is **not** needed: polling meets the 5 s budget and needs no run loop (D26). | no |
| Disk space | `statvfs` (`dailies-ingest::copy::disk_space`) | no |
| Wake lock (P1-T4) | `caffeinate -i -w <pid>` while jobs run (system stays awake, display may sleep) | no |
| AC power / idle gates | `pmset -g batt` ("AC Power") and `ioreg -c IOHIDSystem` (`HIDIdleTime`) | no |
| Sidecars | Found in `Dailies.app/Contents/Resources/sidecars/` (and `sidecars/llama`, `sidecars/whisper`, `sidecars/sherpa`), then `~/dailies-tools`, then `PATH` (Homebrew: `/opt/homebrew/bin`); names have no `.exe` | no |
| sherpa-onnx / onnxruntime | `libsherpa-onnx-c-api.dylib` + `libonnxruntime.dylib` from the same folder (D40) | no |
| Proxy encoder (D35) | Plan order puts `hevc_videotoolbox` / `h264_videotoolbox` first on macOS (no AMF there), then libx265/libx264 | no |
| Webview origin | `tauri://localhost` is in the media/CORS allow list (`webview_origins`) | no |
| Reveal / open | `open -R <file>` / `open <file>` | no |
| Config dir | `~/Library/Application Support/Dailies` | no |
| Start on login | `tauri-plugin-autostart` with a LaunchAgent, `--hidden` | no |
| ONNX execution | CPU (D23). CoreML EP is **not** wired: the `ort` session builder only adds the CPU provider; trying CoreML for SCRFD/ArcFace/SigLIP is a follow-up, measure it the way P0-T4 measured DirectML (it crashed on dynamic shapes there) | no |
| llama.cpp / whisper.cpp | Metal builds (official `llama-<tag>-bin-macos-arm64.zip`; whisper.cpp from Homebrew or built with `-DGGML_METAL=ON`) | no |

## Prerequisites

- macOS 14+ on Apple silicon (arm64). A universal build is possible but doubles the sidecars;
  build arm64 first.
- Xcode Command Line Tools: `xcode-select --install`.
- Rust (`rustup`, stable, the version in `rust-toolchain.toml`), Node 24+, pnpm 12.
- Homebrew for the dev tools: `bash scripts/bootstrap.sh` (installs exiftool, rclone, ffmpeg,
  llama.cpp, whisper-cpp; versions are not pinned there yet).

## Build and test

```sh
git clone <repo> dailies && cd dailies
bash scripts/bootstrap.sh
bash scripts/ci.sh                    # fmt, clippy, tests, typecheck, lint (no VLM)
pnpm -C app install
pnpm -C app tauri dev                 # run the app from source
```

`scripts/ci.sh` exists but has never run on a Mac. Expect to fix: Homebrew paths in
`sidecar::search_dirs` (add `/opt/homebrew/bin` if `PATH` is minimal when launched from
Finder), the sherpa-onnx library name/version check, and any test that assumes `C:\`.

## sherpa-onnx (D40)

Use the official `sherpa-onnx-v2.0.3-osx-universal2-shared.tar.bz2` (or the arm64 variant)
from <https://github.com/k2-fsa/sherpa-onnx/releases/tag/v2.0.3>. Put `lib/` at
`~/dailies-tools/sherpa-onnx-v2.0.3-osx-shared/lib/` for development; the app refuses any
other sherpa-onnx version (its C structs are copied from 2.0.3).

## Installer (`.dmg` / `.app`)

There is no `scripts/fetch-sidecars.sh` yet. The macOS equivalent of
`scripts/fetch-sidecars.ps1` must fill `app/src-tauri/sidecars/` with arm64 binaries from
official sources, pinned and hash-checked like `scripts/sidecars.json`:

- ffmpeg/ffprobe: a static arm64 build (e.g. <https://www.osxexperts.net/> or build from
  source with VideoToolbox, libx265, libwebp, zimg); Homebrew's ffmpeg is dynamically
  linked and can't be bundled as is.
- exiftool: the macOS package from <https://exiftool.org> (Perl; macOS ships Perl).
- rclone: `rclone-v1.76.0-osx-arm64.zip` from downloads.rclone.org (SHA256SUMS).
- llama.cpp: `llama-b12686-bin-macos-arm64.zip` (Metal) from the GitHub release.
- whisper.cpp: build v1.9.6 with `cmake -DGGML_METAL=ON` (no official macOS server binary).
- sherpa-onnx: as above.

Then add a `tauri.bundle.macos.conf.json` with `"targets": ["app", "dmg"]`, the same
`resources` map, and `"macOS": {"minimumSystemVersion": "14.0"}`, and run
`pnpm -C app tauri build --bundles app,dmg --config src-tauri/tauri.bundle.macos.conf.json`.

## Signing and notarization

Unsigned apps are quarantined by Gatekeeper. For anything beyond your own Mac:

1. An Apple Developer ID Application certificate in the login keychain.
2. Every bundled binary signed with the hardened runtime (`codesign --options runtime
   --timestamp`), including each sidecar and dylib; llama.cpp/whisper.cpp need the
   `com.apple.security.cs.disable-library-validation` entitlement if they load unsigned
   plugins, ideally not.
3. `APPLE_SIGNING_IDENTITY`, `APPLE_ID`, `APPLE_PASSWORD` (app-specific), `APPLE_TEAM_ID` set
   for `tauri build`, which signs and submits to `notarytool`, then staples.
4. Check: `spctl -a -vv Dailies.app`, `xcrun stapler validate Dailies.dmg`.

For a personal build on your own Mac: right-click → Open once, or
`xattr -dr com.apple.quarantine /Applications/Dailies.app`.

## Done when (P10-T2 checklist, all unverified)

- [ ] `scripts/ci.sh` green on Apple silicon.
- [ ] The app starts, the tray icon works, closing hides to the tray, start on login works.
- [ ] Plugging in the Pocket 4 Pro (USB) imports within 5 s; the card's second empty volume is
      ignored.
- [ ] Proxies encode with `hevc_videotoolbox` (check `proxies.encoder`), the viewer plays
      them and the LUT toggle works in WKWebView (`tauri://localhost` origin).
- [ ] llama-server reports Metal offload (`offloaded N/N layers`), whisper-server runs on
      Metal, captions and transcripts are produced on the fixture card.
- [ ] sherpa-onnx diarization and SigLIP/face models run (CPU; try CoreML and record numbers).
- [ ] Drive backup connect, upload, restore round trip.
- [ ] `caffeinate` keeps the Mac awake through an overnight run with the display off.
- [ ] A signed, notarized `.dmg` installs on a second Mac without Gatekeeper warnings.
