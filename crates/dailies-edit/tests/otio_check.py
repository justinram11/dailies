# Load a Dailies export with OpenTimelineIO and print what it sees, as JSON (P11-T2).
#
#     python otio_check.py <file.otio | file.fcpxml | file.edl> [rate]
#
# Used by crates/dailies-edit/tests/export.rs when an OTIO venv exists
# (target/otio-venv, `pip install opentimelineio otio-fcpx-xml-adapter
# otio-cmx3600-adapter`). Prints {"ok": true, "clips": [...], "duration": ...} with each
# clip's source start/duration in frames at its rate, the source start as timecode, and
# the media URL, so the Rust side can compare them to what it wrote.
import json
import sys

import opentimelineio as otio


def main():
    path = sys.argv[1]
    kw = {}
    if path.lower().endswith(".edl") and len(sys.argv) > 2:
        kw["rate"] = float(sys.argv[2])
    tl = otio.adapters.read_from_file(path, **kw)
    # The FCPXML adapter returns a collection (one timeline per project).
    while not isinstance(tl, otio.schema.Timeline):
        tl = next(c for c in tl if isinstance(c, (otio.schema.Timeline, otio.schema.SerializableCollection)))
    out = {"ok": True, "name": tl.name, "clips": [], "markers": 0}
    vt = tl.video_tracks()
    out["video_tracks"] = len(vt)
    out["audio_tracks"] = len(tl.audio_tracks())
    for clip in vt[0].find_clips():
        sr = clip.source_range
        rate = sr.start_time.rate
        ref = clip.media_reference
        url = getattr(ref, "target_url", None)
        try:
            tc = otio.opentime.to_timecode(sr.start_time, rate, None)
        except Exception as e:  # noqa: BLE001
            tc = "error: %s" % e
        out["clips"].append({
            "name": clip.name,
            "rate": rate,
            "start": sr.start_time.value,
            "duration": sr.duration.value,
            "duration_s": sr.duration.to_seconds(),
            "start_tc": tc,
            "url": url,
            "markers": len(clip.markers),
            "available_start": ref.available_range.start_time.value if getattr(ref, "available_range", None) else None,
        })
        out["markers"] += len(clip.markers)
    out["duration_s"] = tl.duration().to_seconds()
    if tl.global_start_time is not None:
        out["global_start"] = tl.global_start_time.value
        out["global_rate"] = tl.global_start_time.rate
    print(json.dumps(out))


if __name__ == "__main__":
    main()
