# Third-party software and models

Dailies is licensed under the GNU Affero General Public License v3.0 or later (see [LICENSE](LICENSE)). It builds on the work below. Each part keeps its own license.

## Programs shipped with the Windows installer

The installer (`scripts/build-installer.ps1`) downloads these programs from their official releases, checks them against the SHA-256 hashes in [`scripts/sidecars.json`](scripts/sidecars.json), and installs them next to Dailies. Dailies runs them as separate programs.

| Program | License | Source |
|---|---|---|
| FFmpeg / ffprobe (Gyan.dev "full" build) | GPL-3.0-or-later | <https://ffmpeg.org/> · build: <https://github.com/GyanD/codexffmpeg> |
| ExifTool | Artistic License or GPL-1.0-or-later (same terms as Perl) | <https://exiftool.org/> |
| rclone | MIT | <https://github.com/rclone/rclone> |
| llama.cpp | MIT | <https://github.com/ggml-org/llama.cpp> |
| whisper.cpp | MIT | <https://github.com/ggml-org/whisper.cpp> |
| sherpa-onnx (includes ONNX Runtime) | Apache-2.0 (ONNX Runtime: MIT) | <https://github.com/k2-fsa/sherpa-onnx> |

**FFmpeg source code:** the FFmpeg build shipped with Dailies is version 9.0.2. Its complete source is at <https://ffmpeg.org/releases/> and the build scripts are at <https://github.com/GyanD/codexffmpeg>. If you'd like a copy of the exact source on request, open an issue on this repository.

## AI models (downloaded on first run, never bundled)

Dailies downloads these models from their publishers when you ask it to (first-run wizard, or `dailiesd models download`). They aren't part of this repository or the installer. Read each license before you use a model.

| Model | Used for | License |
|---|---|---|
| Whisper large-v3-turbo (ggml) | Transcripts | MIT |
| Silero VAD | Finding speech | MIT |
| pyannote segmentation 3.0 (sherpa-onnx export) | Who is talking when | MIT |
| 3D-Speaker ERes2Net | Recognising voices | Apache-2.0 |
| InsightFace `buffalo_l` (face detector and recogniser) | Recognising faces | **Non-commercial research use only** |
| SigLIP 2 base (ONNX) | Searching by what is visible | Apache-2.0 |
| Qwen3-Embedding-0.6B | Searching by meaning | Apache-2.0 |
| Qwen3.6-35B-A3B (GGUF) | Scene captions, day summaries, search rewriting | Apache-2.0 |

The InsightFace face models aren't licensed for commercial use. That's fine for your own family library, but if you use Dailies commercially, turn face recognition off or swap in a model whose license allows it.

## Colour LUTs

Dailies doesn't include DJI's LUTs. Download them from DJI's website and put them in your library's `luts` folder.

## Rust and JavaScript libraries

Dailies uses several hundred open source Rust crates and a few JavaScript packages (React, Tauri). They're almost all under MIT, Apache-2.0, BSD, ISC, Zlib, MPL-2.0 or Unicode licenses, all compatible with the AGPL. The full list, with versions, is in `Cargo.lock` and `app/pnpm-lock.yaml`. Run `cargo metadata` or `pnpm licenses list` to see each one's license.

## Trademarks

DJI, Osmo and Osmo Pocket are trademarks of SZ DJI Technology Co., Ltd. Canon and EOS are trademarks of Canon Inc. Google Drive is a trademark of Google LLC. DaVinci Resolve is a trademark of Blackmagic Design Pty. Ltd. Dailies isn't affiliated with or endorsed by any of them.
