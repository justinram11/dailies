# Build the Windows installer (P10-T1): NSIS, per-user (no admin), with the sidecars.
#
#   powershell -ExecutionPolicy Bypass -File scripts\build-installer.ps1 [-SkipFetch]
#
# 1. scripts\fetch-sidecars.ps1: ffmpeg/ffprobe, ExifTool, rclone, llama-server (Vulkan),
#    whisper-server, sherpa-onnx + onnxruntime from their official sources, pinned and
#    SHA-256 checked (scripts\sidecars.json) -> app\src-tauri\sidecars\ (gitignored).
# 2. pnpm build (the phone app is embedded in dailiesd), then cargo build --release of
#    dailiesd and dailies-mcp-stdio -> app\src-tauri\sidecars-bin\.
# 3. tauri build --bundles nsis with app\src-tauri\tauri.bundle.conf.json merged in (the
#    bundle settings live there so a plain `cargo build` never needs the sidecars).
#
# The installer is NOT code-signed (no certificate): SmartScreen warns on first run, and a
# PC with Smart App Control on blocks it. See docs/plan/phase-10-polish.md.
param([switch]$SkipFetch)
$ErrorActionPreference = 'Stop'
$root = Resolve-Path "$PSScriptRoot\.."
if (-not $SkipFetch) {
  & powershell -NoProfile -ExecutionPolicy Bypass -File "$PSScriptRoot\fetch-sidecars.ps1"
  if ($LASTEXITCODE -ne 0) { throw 'fetch-sidecars failed' }
}
Push-Location $root
try {
  # The phone app (app/dist-mobile) is embedded into dailies-service at compile time, so the
  # frontend is built before dailiesd (P12-T4); tauri build runs it again for the app.
  pnpm -C app build
  if ($LASTEXITCODE -ne 0) { throw 'pnpm build failed' }
  cargo build --release -p dailiesd -p dailies-mcp-stdio
  if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
  $bin = "$root\app\src-tauri\sidecars-bin"
  New-Item -ItemType Directory -Force $bin | Out-Null
  Copy-Item "$root\target\release\dailiesd.exe", "$root\target\release\dailies-mcp-stdio.exe" $bin -Force
  pnpm -C app tauri build --bundles nsis --config src-tauri/tauri.bundle.conf.json
  if ($LASTEXITCODE -ne 0) { throw 'tauri build failed' }
  $out = Get-ChildItem "$root\target\release\bundle\nsis\*.exe" | Sort-Object LastWriteTime -Descending | Select-Object -First 1
  $hash = (Get-FileHash -Algorithm SHA256 $out.FullName).Hash.ToLowerInvariant()
  Write-Host ("installer: {0} ({1:N0} MB) sha256 {2}" -f $out.FullName, ($out.Length / 1MB), $hash)
} finally {
  Pop-Location
}
