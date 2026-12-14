# Assemble the sidecars the Windows installer bundles (P10-T1) into app/src-tauri/sidecars/.
#
# Every archive comes from its project's official URL at a pinned version and is checked
# against the SHA-256 in scripts/sidecars.json before anything is unpacked. Downloads are
# cached (-Cache) and reused only when their hash matches. Nothing here is committed.
#
# whisper.cpp has no official Vulkan build for Windows, so the Vulkan whisper-server comes
# from -WhisperVulkanDir (a build of the pinned v1.9.6 source, e.g. what scripts/bootstrap.ps1
# makes in dailies-tools), or is built here from the pinned source with -BuildWhisperVulkan
# (needs the Vulkan SDK and VS Build Tools); otherwise the official CPU build is bundled.
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File scripts\fetch-sidecars.ps1 [-Out DIR] [-Cache DIR]
#       [-WhisperVulkanDir DIR | -BuildWhisperVulkan] [-Clean]
param(
  [string]$Out = "$PSScriptRoot\..\app\src-tauri\sidecars",
  [string]$Cache = "$env:LOCALAPPDATA\dailies-build\cache",
  [string]$WhisperVulkanDir = "$env:USERPROFILE\dailies-tools\whisper.cpp-1.9.6-vulkan",
  [switch]$BuildWhisperVulkan,
  [switch]$Clean
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$tar = "$env:SystemRoot\System32\tar.exe"   # bsdtar: zip and bzip2, unlike Git's GNU tar
$manifest = Get-Content -Raw "$PSScriptRoot\sidecars.json" | ConvertFrom-Json
$items = $manifest.'windows-x64'

function Sha256($path) { (Get-FileHash -Algorithm SHA256 $path).Hash.ToLowerInvariant() }

function Fetch($item) {
  $name = Split-Path $item.url -Leaf
  $dest = Join-Path $Cache $name
  if ((Test-Path $dest) -and ((Sha256 $dest) -eq $item.sha256)) { Write-Host "cached $name"; return $dest }
  $urls = @($item.url)
  if ($item.fallback_url) { $urls += $item.fallback_url }
  foreach ($u in $urls) {
    Write-Host "get    $u"
    & curl.exe -L --fail --retry 3 --silent --show-error -o "$dest.part" $u
    if ($LASTEXITCODE -ne 0) { Write-Warning "download failed ($LASTEXITCODE): $u"; continue }
    $got = Sha256 "$dest.part"
    if ($got -ne $item.sha256) {
      Remove-Item "$dest.part"
      throw "SHA-256 mismatch for $name from $u`n  want $($item.sha256)`n  got  $got"
    }
    Move-Item -Force "$dest.part" $dest
    return $dest
  }
  throw "could not download $name"
}

function Unpack($archive, $work) {
  New-Item -ItemType Directory -Force $work | Out-Null
  & $tar -xf $archive -C $work
  if ($LASTEXITCODE -ne 0) { throw "could not unpack $archive" }
}

function Place($work, $from, $to, $optional) {
  $src = Join-Path $work $from
  $dst = Join-Path $Out $to
  if ($from.Contains('*')) {
    $hits = Get-ChildItem $src -File -ErrorAction SilentlyContinue
    if (-not $hits) { if ($optional) { return }; throw "nothing matches $from" }
    New-Item -ItemType Directory -Force $dst | Out-Null
    $hits | ForEach-Object { Copy-Item $_.FullName $dst -Force }
    return
  }
  if (-not (Test-Path $src)) { if ($optional) { return }; throw "$from not in the archive" }
  New-Item -ItemType Directory -Force (Split-Path $dst) | Out-Null
  if ((Get-Item $src).PSIsContainer) { Copy-Item $src $dst -Recurse -Force } else { Copy-Item $src $dst -Force }
}

if ($Clean -and (Test-Path $Out)) { Remove-Item -Recurse -Force $Out }
New-Item -ItemType Directory -Force $Out, $Cache, "$Out\LICENSES" | Out-Null
$Out = (Resolve-Path $Out).Path
$scratch = Join-Path $Cache ("work-" + [guid]::NewGuid().ToString('N').Substring(0, 8))
$sources = @()

$vulkanWhisper = $null
if ($BuildWhisperVulkan) {
  $src = $items | Where-Object { $_.role -eq 'whisper-source' }
  $tgz = Fetch $src
  $w = Join-Path $scratch 'whisper-src'
  Unpack $tgz $w
  $cmake = 'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe'
  if (-not $env:VULKAN_SDK) { throw 'VULKAN_SDK is not set (install the Vulkan SDK)' }
  $s = Join-Path $w 'whisper.cpp-1.9.6'
  & $cmake -S $s -B "$s\build-vk" -G 'Visual Studio 17 2022' -A x64 -DGGML_VULKAN=ON -DWHISPER_BUILD_TESTS=OFF
  & $cmake --build "$s\build-vk" --config Release -j 16
  $vulkanWhisper = "$s\build-vk\bin\Release"
  $sources += [ordered]@{ id = 'whisper.cpp-vulkan'; version = '1.9.6 built here'; url = $src.url; sha256 = $src.sha256 }
} elseif ($WhisperVulkanDir -and (Test-Path "$WhisperVulkanDir\whisper-server.exe")) {
  $vulkanWhisper = $WhisperVulkanDir
}

foreach ($item in $items) {
  if ($item.role -eq 'whisper-source') { continue }
  if ($item.role -eq 'whisper-fallback' -and $vulkanWhisper) { continue }
  $archive = Fetch $item
  $w = Join-Path $scratch $item.id
  Unpack $archive $w
  foreach ($f in $item.files) { Place $w $f.from $f.to ([bool]$f.optional) }
  $sources += [ordered]@{ id = $item.id; version = $item.version; url = $item.url; sha256 = $item.sha256; licence = $item.licence }
}

if ($vulkanWhisper) {
  New-Item -ItemType Directory -Force "$Out\whisper" | Out-Null
  foreach ($n in @('whisper-server.exe', 'whisper-cli.exe')) { Copy-Item "$vulkanWhisper\$n" "$Out\whisper\" -Force }
  Get-ChildItem "$vulkanWhisper\*.dll" | Where-Object { $_.Name -notlike 'parakeet*' } | ForEach-Object { Copy-Item $_.FullName "$Out\whisper\" -Force }
  $files = Get-ChildItem "$Out\whisper" -File | ForEach-Object { [ordered]@{ file = "whisper/$($_.Name)"; sha256 = (Sha256 $_.FullName) } }
  $sources += [ordered]@{ id = 'whisper.cpp-vulkan'; version = '1.9.6, built from the pinned source with -DGGML_VULKAN=ON'; from = $vulkanWhisper; files = $files; licence = 'MIT' }
}

# Provenance: what went in, from where, with which hashes.
$listing = Get-ChildItem $Out -Recurse -File | Where-Object { $_.Name -ne 'SOURCES.json' } |
  ForEach-Object { [ordered]@{ path = $_.FullName.Substring($Out.Length + 1).Replace('\', '/'); bytes = $_.Length } }
[ordered]@{ generated = (Get-Date).ToUniversalTime().ToString('o'); sources = $sources; files = $listing } |
  ConvertTo-Json -Depth 6 | Set-Content -Encoding utf8 "$Out\SOURCES.json"

Remove-Item -Recurse -Force $scratch -ErrorAction SilentlyContinue
$total = ($listing | ForEach-Object { $_.bytes } | Measure-Object -Sum).Sum
Write-Host ("sidecars ready in {0}: {1} files, {2:N0} MB" -f $Out, $listing.Count, ($total / 1MB))

# Smoke check: each sidecar prints a version (some print it on stderr).
$ErrorActionPreference = 'Continue'
& "$Out\ffmpeg.exe" -hide_banner -version | Select-Object -First 1
& "$Out\rclone.exe" version | Select-Object -First 1
& "$Out\exiftool.exe" -ver
cmd /c "`"$Out\llama\llama-server.exe`" --version 2>&1" | Select-String 'version' | Select-Object -First 1
if (-not (Test-Path "$Out\whisper\whisper-server.exe")) { throw 'whisper-server missing' }
if (-not (Test-Path "$Out\sherpa\sherpa-onnx-c-api.dll")) { throw 'sherpa-onnx missing' }
