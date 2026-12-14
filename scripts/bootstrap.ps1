# Dailies dev bootstrap for Windows (P0-T1). Idempotent: skips what is already installed.
# Usage:  powershell -ExecutionPolicy Bypass -File scripts\bootstrap.ps1 [-ToolsDir C:\Users\<you>\dailies-tools] [-SkipAI]
# Versions known to work are pinned in docs/dev-setup.md. winget installs may show UAC prompts.
param(
  [string]$ToolsDir = "$env:USERPROFILE\dailies-tools",
  [string]$LlamaBuild = "b12686",          # llama.cpp release tag (Vulkan x64 build)
  [string]$WhisperBuild = "b5907",         # whisper.cpp v1.9.6 release assets (CPU x64; no official Vulkan Windows build)
  [string]$SherpaVersion = "2.0.3",        # sherpa-onnx shared C API (VAD, diarization, P4); dailies-ai pins this version
  [switch]$SkipAI
)
$ErrorActionPreference = 'Stop'

function Have($cmd) { [bool](Get-Command $cmd -ErrorAction SilentlyContinue) }
function WingetInstall($id, $extra = @()) {
  $listed = winget list --id $id -e --accept-source-agreements 2>$null | Select-String $id
  if ($listed) { Write-Host "ok   $id (already installed)"; return }
  Write-Host "get  $id"
  winget install --id $id -e --silent --accept-package-agreements --accept-source-agreements --disable-interactivity @extra
  if ($LASTEXITCODE -ne 0) { Write-Warning "winget install $id failed ($LASTEXITCODE)" }
}

# --- Core toolchain ---
WingetInstall 'Microsoft.VisualStudio.2022.BuildTools' @('--override', '--quiet --wait --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended')
WingetInstall 'Rustlang.Rustup'
WingetInstall 'OpenJS.NodeJS'           # any current LTS/current works; dev box has 26.x
WingetInstall 'pnpm.pnpm'
WingetInstall 'OliverBetz.ExifTool'
WingetInstall 'Rclone.Rclone'
WingetInstall 'Gyan.FFmpeg'
WingetInstall 'KhronosGroup.VulkanSDK'  # needs admin; provides glslc for the whisper.cpp Vulkan build

# refresh PATH for this session
$env:Path = [Environment]::GetEnvironmentVariable('Path', 'Machine') + ';' + [Environment]::GetEnvironmentVariable('Path', 'User')
if (Have rustup) { rustup default stable-x86_64-pc-windows-msvc | Out-Null }

# --- AI runtimes (official GitHub release zips) ---
if (-not $SkipAI) {
  New-Item -ItemType Directory -Force "$ToolsDir\dl" | Out-Null
  $llamaDir = "$ToolsDir\llama.cpp-$LlamaBuild-vulkan"
  if (-not (Test-Path "$llamaDir\llama-server.exe")) {
    $zip = "$ToolsDir\dl\llama-$LlamaBuild-bin-win-vulkan-x64.zip"
    Invoke-WebRequest "https://github.com/ggml-org/llama.cpp/releases/download/$LlamaBuild/llama-$LlamaBuild-bin-win-vulkan-x64.zip" -OutFile $zip
    Expand-Archive $zip -DestinationPath $llamaDir -Force
  }
  $whisperDir = "$ToolsDir\whisper.cpp-1.9.6-cpu"
  if (-not (Test-Path "$whisperDir\Release\whisper-cli.exe")) {
    $zip = "$ToolsDir\dl\whisper-$WhisperBuild-bin-x64.zip"
    Invoke-WebRequest "https://github.com/ggml-org/whisper.cpp/releases/download/$WhisperBuild/whisper-bin-x64.zip" -OutFile $zip
    Expand-Archive $zip -DestinationPath $whisperDir -Force
  }
  # whisper.cpp Vulkan: no official Windows build, so build v1.9.6 from source
  $vkDir = "$ToolsDir\whisper.cpp-1.9.6-vulkan"
  if (-not (Test-Path "$vkDir\whisper-cli.exe")) {
    $sdk = [Environment]::GetEnvironmentVariable('VULKAN_SDK', 'Machine')
    $cmake = 'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe'
    if ($sdk -and (Test-Path $cmake)) {
      $env:VULKAN_SDK = $sdk; $env:Path = "$sdk\Bin;$env:Path"
      New-Item -ItemType Directory -Force "$ToolsDir\src" | Out-Null
      $tgz = "$ToolsDir\dl\whisper-src-v1.9.6.tar.gz"
      if (-not (Test-Path $tgz)) { Invoke-WebRequest 'https://github.com/ggml-org/whisper.cpp/archive/refs/tags/v1.9.6.tar.gz' -OutFile $tgz }
      tar -xzf $tgz -C "$ToolsDir\src"
      $src = "$ToolsDir\src\whisper.cpp-1.9.6"
      & $cmake -S $src -B "$src\build-vk" -G 'Visual Studio 17 2022' -A x64 -DGGML_VULKAN=ON -DWHISPER_BUILD_TESTS=OFF
      & $cmake --build "$src\build-vk" --config Release -j 16
      New-Item -ItemType Directory -Force $vkDir | Out-Null
      Copy-Item "$src\build-vk\bin\Release\*.exe", "$src\build-vk\bin\Release\*.dll" $vkDir
    } else { Write-Warning 'Vulkan SDK or VS cmake missing: skipping the whisper.cpp Vulkan build (CPU build still installed)' }
  }
  # sherpa-onnx: the official shared C API library (P4-T1/T3, D40). Loaded at run time by
  # dailies-ai, which refuses any other version (its C structs are copied from this release).
  $sherpaDir = "$ToolsDir\sherpa-onnx-v$SherpaVersion-win-x64-shared"
  if (-not (Test-Path "$sherpaDir\lib\sherpa-onnx-c-api.dll")) {
    $name = "sherpa-onnx-v$SherpaVersion-win-x64-shared-MD-Release-no-tts-lib"
    $tbz = "$ToolsDir\dl\$name.tar.bz2"
    if (-not (Test-Path $tbz)) {
      Invoke-WebRequest "https://github.com/k2-fsa/sherpa-onnx/releases/download/v$SherpaVersion/$name.tar.bz2" -OutFile $tbz
    }
    tar -xjf $tbz -C "$ToolsDir\dl"
    New-Item -ItemType Directory -Force $sherpaDir | Out-Null
    Copy-Item -Recurse -Force "$ToolsDir\dl\$name\lib" $sherpaDir
  }
  Write-Host "AI runtimes in $ToolsDir (add $llamaDir and $whisperDir\Release to PATH, or let P1-T6 sidecar management find them)"
}

# --- Report ---
$checks = [ordered]@{
  'cargo'    = { cargo --version }
  'pnpm'     = { pnpm --version }
  'exiftool' = { exiftool -ver }
  'rclone'   = { (rclone version)[0] }
  'ffmpeg'   = { (ffmpeg -version)[0] }
}
foreach ($k in $checks.Keys) { try { Write-Host ("{0,-9} {1}" -f $k, (& $checks[$k])) } catch { Write-Warning "$k missing" } }
if (-not $SkipAI) {
  & "$ToolsDir\llama.cpp-$LlamaBuild-vulkan\llama-server.exe" --version 2>&1 | Select-Object -First 1
  & "$ToolsDir\llama.cpp-$LlamaBuild-vulkan\llama-cli.exe" --list-devices 2>&1 | Select-String 'Vulkan'
}
