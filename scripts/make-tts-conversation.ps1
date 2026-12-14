# Build the synthetic two-person conversation used by the P4 tests (no real multi-person
# clip exists yet). Windows SAPI voices (Microsoft David = speaker A,
# Microsoft Zira = speaker B) speak alternating lines; each voice is written as its own
# 16 kHz mono FLAC on a shared timeline (silence while the other talks), so the tests can
# build both a single-mic mix and a two-mic stereo file (with bleed) from them.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\make-tts-conversation.ps1
#
# Output: crates/dailies-ai/tests/fixtures/tts-{a,b}.flac and tts-script.json (checked in).
# Needs ffmpeg on PATH and the two SAPI voices that ship with Windows 10/11 (en-US).
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$out = Join-Path $root 'crates\dailies-ai\tests\fixtures'
New-Item -ItemType Directory -Force $out | Out-Null
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("dailies-tts-" + [guid]::NewGuid())
New-Item -ItemType Directory -Force $tmp | Out-Null

$lines = @(
  @('A', 'Did you pack the tent for the beach trip on Saturday?'),
  @('B', 'Yes, the tent and the blue cooler are already in the car.'),
  @('A', 'Great. Then we only need sandwiches and some water.'),
  @('B', 'I will make the sandwiches tonight after dinner.'),
  @('A', 'Perfect, let us leave at eight in the morning.'),
  @('B', 'Eight is fine, but wake the kids up early.')
)
$voices = @{ A = 'Microsoft David Desktop'; B = 'Microsoft Zira Desktop' }

Add-Type -AssemblyName System.Speech
$fmt = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(16000, [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen, [System.Speech.AudioFormat.AudioChannel]::Mono)
$t = 1.0      # start after 1 s of silence
$gap = 0.7
$script = @()
$parts = @{ A = @(); B = @() }
for ($i = 0; $i -lt $lines.Count; $i++) {
  $who, $text = $lines[$i]
  $s = New-Object System.Speech.Synthesis.SpeechSynthesizer
  $s.SelectVoice($voices[$who])
  $wav = Join-Path $tmp "u$i.wav"
  $s.SetOutputToWaveFile($wav, $fmt)
  $s.Speak($text)
  $s.Dispose()
  $dur = [double](& ffprobe -v error -show_entries format=duration -of csv=p=0 $wav)
  $script += [pscustomobject]@{ speaker = $who; t0 = [math]::Round($t, 3); t1 = [math]::Round($t + $dur, 3); text = $text }
  $parts[$who] += , @($wav, $t)
  $t += $dur + $gap
}
$total = $t + 0.5
foreach ($who in 'A', 'B') {
  $args = @('-v', 'error', '-y')
  $filters = @()
  $k = 0
  foreach ($p in $parts[$who]) {
    $args += @('-i', $p[0])
    $filters += "[$k]adelay=$([int]($p[1] * 1000))|$([int]($p[1] * 1000))[d$k]"
    $k++
  }
  $mix = ($(0..($k - 1) | ForEach-Object { "[d$_]" }) -join '') + "amix=inputs=$($k):normalize=0:duration=longest,apad=whole_dur=$total,atrim=0:$total[o]"
  $fc = ($filters -join ';') + ';' + $mix
  & ffmpeg @args -filter_complex $fc -map '[o]' -ar 16000 -ac 1 -sample_fmt s16 -c:a flac (Join-Path $out "tts-$($who.ToLower()).flac")
  if ($LASTEXITCODE -ne 0) { throw "ffmpeg failed for $who" }
}
$script | ConvertTo-Json | Set-Content -Encoding utf8 (Join-Path $out 'tts-script.json')
Remove-Item -Recurse -Force $tmp
Get-ChildItem $out | Format-Table Name, Length
