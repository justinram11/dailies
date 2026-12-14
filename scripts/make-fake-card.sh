#!/usr/bin/env bash
# Build the synthetic fake Pocket 4 Pro card used by the fast ingest tests (P2-T1/T2).
# Reproduces the card-layout quirks from docs/findings/footage.md with tiny files:
# .Trashes with a Mac-deleted clip, its orphan LRF and THM, AppleDouble junk, Windows
# system folders, the camera's index, a DJI_002 rollover folder, files the profile doesn't
# know (a photo-like JPG, an unknown DCIM folder), a slow-motion clip with its AAC, and
# clips with each kind of colour tag (D-Log, HLG, Rec.709, none, an unknown value).
#
#   bash scripts/make-fake-card.sh        # needs ffmpeg with libx265 on PATH
#
# Output: crates/dailies-ingest/tests/fixtures/fake-card/ (checked in, ~150 KB).
set -euo pipefail
OUT="$(cd "$(dirname "$0")/.." && pwd)/crates/dailies-ingest/tests/fixtures/fake-card"
rm -rf "$OUT"
D1="$OUT/DCIM/DJI_001"; D2="$OUT/DCIM/DJI_002"; T1="$OUT/MISC/THM/DJI_001"
mkdir -p "$D1" "$D2" "$T1" "$OUT/MISC/IDX" "$OUT/.Trashes/501" "$OUT/.fseventsd" \
  "$OUT/System Volume Information" "$OUT/\$RECYCLE.BIN" "$OUT/DCIM/PANORAMA/100"

ff() { ffmpeg -v error -y "$@"; }
# clip <out> <duration s> <audio yes|no> <creation_time> [gamma tag]
clip() {
  local out=$1 dur=$2 audio=$3 ctime=$4 gamma=${5:-}
  local args=(-f lavfi -i "testsrc2=s=64x36:r=30000/1001:d=$dur")
  [ "$audio" = yes ] && args+=(-f lavfi -i "sine=f=440:d=$dur:sample_rate=48000" -ac 2 -c:a aac -b:a 32k)
  args+=(-c:v libx265 -pix_fmt yuv420p10le -x265-params log-level=error -tag:v hvc1
         -movflags +use_metadata_tags
         -metadata "com.dji.camera.CameraSerialNumber=FAKE0001"
         -metadata "com.dji.camera.CameraModel=PP-041"
         -metadata "creation_time=$ctime")
  [ -n "$gamma" ] && args+=(-metadata "com.dji.camera.ColorGammaSxS=$gamma")
  ff "${args[@]}" "$out"
}
# Every file gets distinct bytes (size argument), or dedup would rightly merge them.
lrf() { ff -f lavfi -i "testsrc2=s=$2:r=30000/1001:d=1" -c:v libx265 -pix_fmt yuv420p \
          -x265-params log-level=error -tag:v hvc1 -f mp4 "$1"; }
jpg() { ff -f lavfi -i "testsrc2=s=$2:d=1" -frames:v 1 -c:v mjpeg -f mjpeg "$1"; }

# Synced (filename in UTC+8), D-Log, with LRF + THM/SCR.
clip "$D1/DJI_20261125075231_0002_D.MP4" 1 yes 2026-11-24T23:52:31Z D-Log
lrf  "$D1/DJI_20261125075231_0002_D.LRF" 32x18
jpg  "$T1/DJI_20261125075231_0002_D.THM" 32x18; jpg "$T1/DJI_20261125075231_0002_D.SCR" 48x27
# Unsynced (local time labelled UTC), HLG.
clip "$D1/DJI_20261124160000_0003_D.MP4" 1 yes 2026-11-24T16:00:00Z "Rec.2100 HLG"
# Slow motion: no audio track, 4 s of video, 1 s of real-time AAC, no LRF.
clip "$D1/DJI_20261125083101_0012_D.MP4" 4 no 2026-11-25T00:31:01Z Rec.709
ff -f lavfi -i "sine=f=440:d=1:sample_rate=48000" -ac 2 -c:a aac -b:a 32k -f adts \
   "$D1/DJI_20261125083101_0012_D.AAC"
# Folder rollover: no colour tag (heuristic) and an unknown tag value.
clip "$D2/DJI_20261125090000_0004_D.MP4" 1 yes 2026-11-25T01:00:00Z
clip "$D2/DJI_20261125090100_0005_D.MP4" 1 yes 2026-11-25T01:01:00Z D-Log3
# Clip 0001 deleted on a Mac: MP4 in .Trashes, orphan LRF and THM left behind.
clip "$OUT/.Trashes/501/DJI_20261124154044_0001_D.MP4" 1 yes 2026-11-24T15:40:44Z Rec.709
lrf  "$D1/DJI_20261124154044_0001_D.LRF" 48x27
jpg  "$T1/DJI_20261124154044_0001_D.THM" 64x36
# Files the profile doesn't know: copied as unclassified, never silently skipped.
jpg  "$D1/DJI_20261125100000_0006.JPG" 80x45
jpg  "$OUT/DCIM/PANORAMA/100/PANO_0001.JPG" 96x54
# Junk that must be ignored.
head -c 4096 /dev/zero > "$D1/._DJI_20261125075231_0002_D.MP4"
printf 'fake camera index' > "$OUT/MISC/PP-041.db"
printf 'idx' > "$OUT/MISC/IDX/0001.idx"
printf 'uuid' > "$OUT/.fseventsd/fseventsd-uuid"
printf 'guid' > "$OUT/System Volume Information/IndexerVolumeGuid"
printf '[.ShellClassInfo]' > "$OUT/\$RECYCLE.BIN/desktop.ini"
du -sh "$OUT"
