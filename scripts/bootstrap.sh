#!/usr/bin/env bash
# Dailies dev bootstrap for macOS (stub, P0-T1). Not yet exercised: the macOS build is P10-T2.
# Mirrors scripts/bootstrap.ps1 using Homebrew. Versions to match are in docs/dev-setup.md.
set -euo pipefail
command -v brew >/dev/null || { echo "install Homebrew first: https://brew.sh"; exit 1; }
xcode-select -p >/dev/null 2>&1 || xcode-select --install || true
command -v rustup >/dev/null || curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
brew install node pnpm exiftool rclone ffmpeg
# AI runtimes: Metal builds come from Homebrew (or the official macOS release zips).
brew install llama.cpp whisper-cpp
cargo --version; pnpm --version; exiftool -ver; rclone version | head -1; llama-server --version; whisper-cli --help | head -1
echo "TODO(P10-T2): verify on a real Mac; pin versions; Metal offload check in llama-server logs."
