# Build the synthetic multi-voice set used by the P4-T4 cross-clip voice linking tests (no
# real multi-person footage exists yet). Each voice speaks seven different
# sentences, each written as its own 16 kHz mono FLAC, so the test can lay them out on the
# timelines of several fake clips (one mic, two mics with bleed, the built-in mic with the
# operator close and everyone else further away).
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\make-tts-voices.ps1
#
# Voices (all ship with Windows 10/11, en-US):
#   david  Microsoft David Desktop (SAPI)            - the camera operator in the tests
#   zira   Microsoft Zira Desktop (SAPI)
#   mark   Microsoft Mark (OneCore, through WinRT)
#   kid    Zira shifted up 30 % in pitch and formants (a child-like voice)
#   deep   David shifted down 15 % (a stranger heard once)
# Output: crates/dailies-ai/tests/fixtures/voices/<voice>-<n>.flac and voices.json
# (checked in). Needs ffmpeg/ffprobe on PATH.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$out = Join-Path $root 'crates\dailies-ai\tests\fixtures\voices'
New-Item -ItemType Directory -Force $out | Out-Null
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("dailies-voices-" + [guid]::NewGuid())
New-Item -ItemType Directory -Force $tmp | Out-Null

$sentences = @{
  david = @(
    'Okay, we are rolling, say hello to the camera.',
    'Look over there, the boat is coming into the harbour.',
    'I think we should head back before it gets dark.',
    'Can you hold this for a second while I check the battery?',
    'That was a great shot, let us do one more take.',
    'Wait, I need to change the memory card first.',
    'Everybody squeeze in so I can get the whole group.'
  )
  zira = @(
    'The kids have been asking about the museum all week.',
    'I packed extra socks because the grass will be wet.',
    'Do you remember where we parked the car this morning?',
    'My sister is coming over for dinner on Friday night.',
    'Let me know when you want to stop for coffee.',
    'The bakery on the corner closes early on Sundays.',
    'I told your mother we would call her tonight.'
  )
  mark = @(
    'The traffic on the bridge was terrible again today.',
    'I finally fixed the gate in the back garden.',
    'We could try the new pizza place near the station.',
    'The game starts at seven, so we have plenty of time.',
    'Grandma called and said she loves the photos.',
    'The car needs new tyres before the winter trip.',
    'I will pick up the kids from school tomorrow.'
  )
  kid = @(
    'Can we go to the playground after lunch, please?',
    'I found a really big snail under the leaves.',
    'Look at my drawing, it is a dragon with wings.',
    'I want the red balloon, not the blue one.',
    'Watch me jump all the way across the puddle.',
    'My tooth is wobbly, do you want to see it?',
    'Can I have a turn with the camera after you?'
  )
  deep = @(
    'Excuse me, do you know which way the train station is?',
    'Thanks, have a good afternoon.',
    'It has been a long time since I came down here.',
    'The ferry leaves every half hour in the summer.',
    'Sorry, I think you dropped your glove.',
    'The view from the top of the hill is lovely.',
    'I am waiting for my friend, she is always late.'
  )
}
# Voice → (engine, voice name, pitch factor).
$voices = [ordered]@{
  david = @('sapi', 'Microsoft David Desktop', 1.0)
  zira  = @('sapi', 'Microsoft Zira Desktop', 1.0)
  mark  = @('winrt', 'Microsoft Mark', 1.0)
  kid   = @('sapi', 'Microsoft Zira Desktop', 1.3)
  deep  = @('sapi', 'Microsoft David Desktop', 0.85)
}

Add-Type -AssemblyName System.Speech
Add-Type -AssemblyName System.Runtime.WindowsRuntime
$null = [Windows.Media.SpeechSynthesis.SpeechSynthesizer, Windows.Media.SpeechSynthesis, ContentType = WindowsRuntime]
$asTask = [System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
  $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'
} | Select-Object -First 1
$fmt = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(16000, [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen, [System.Speech.AudioFormat.AudioChannel]::Mono)

function Say-Sapi($voice, $text, $wav) {
  $s = New-Object System.Speech.Synthesis.SpeechSynthesizer
  $s.SelectVoice($voice)
  $s.SetOutputToWaveFile($wav, $fmt)
  $s.Speak($text)
  $s.Dispose()
}
function Say-WinRT($voice, $text, $wav) {
  $s = New-Object Windows.Media.SpeechSynthesis.SpeechSynthesizer
  $s.Voice = [Windows.Media.SpeechSynthesis.SpeechSynthesizer]::AllVoices | Where-Object { $_.DisplayName -eq $voice } | Select-Object -First 1
  if (-not $s.Voice) { throw "voice $voice not installed" }
  $task = $asTask.MakeGenericMethod([Windows.Media.SpeechSynthesis.SpeechSynthesisStream]).Invoke($null, @($s.SynthesizeTextToStreamAsync($text)))
  $task.Wait()
  $src = [System.IO.WindowsRuntimeStreamExtensions]::AsStreamForRead($task.Result)
  $dst = [System.IO.File]::Create($wav)
  $src.CopyTo($dst)
  $dst.Dispose(); $src.Dispose(); $s.Dispose()
}

$index = @()
foreach ($name in $voices.Keys) {
  $engine, $voice, $pitch = $voices[$name]
  for ($i = 0; $i -lt $sentences[$name].Count; $i++) {
    $text = $sentences[$name][$i]
    $wav = Join-Path $tmp "$name-$i.wav"
    if ($engine -eq 'sapi') { Say-Sapi $voice $text $wav } else { Say-WinRT $voice $text $wav }
    $flac = Join-Path $out "$name-$i.flac"
    # Pitch and formants shift together (resample), the tempo is put back.
    $af = if ($pitch -ne 1.0) {
      "aresample=16000,asetrate=$([int](16000 * $pitch)),aresample=16000,atempo=$([math]::Round(1 / $pitch, 4))"
    } else { 'aresample=16000' }
    & ffmpeg -v error -y -i $wav -af $af -ac 1 -ar 16000 -sample_fmt s16 -c:a flac $flac
    if ($LASTEXITCODE -ne 0) { throw "ffmpeg failed for $name-$i" }
    $dur = [double](& ffprobe -v error -show_entries format=duration -of csv=p=0 $flac)
    $index += [pscustomobject]@{ voice = $name; n = $i; file = "$name-$i.flac"; duration = [math]::Round($dur, 3); text = $text }
  }
}
$index | ConvertTo-Json | Set-Content -Encoding utf8 (Join-Path $out 'voices.json')
Remove-Item -Recurse -Force $tmp
Get-ChildItem $out | Measure-Object -Property Length -Sum | ForEach-Object { "{0} files, {1:N0} bytes" -f $_.Count, $_.Sum }
