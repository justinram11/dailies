# Dailies -> DaVinci Resolve bridge (P11-T3). Run by dailies-edit with a JSON plan:
#
#     ResolvePython resolve_bridge.py plan.json
#
# Creates a NEW project (refuses a name that already exists), sets the timeline rate,
# size and drop-frame mode, imports the originals, builds the timeline item by item with
# exact source/record frames, applies the DJI LUT (or a colour-space transform) per clip,
# adds markers from captions and the transcript, saves, and prints one JSON line with what
# it did. It never opens, changes or deletes any other project; with "cleanup": true (the
# automated test only) it closes and deletes the project it just created.
import json
import os
import sys
import traceback


def out(obj, code=0):
    sys.stdout.write("DAILIES_RESULT " + json.dumps(obj) + "\n")
    sys.stdout.flush()
    sys.exit(code)


def connect():
    try:
        import DaVinciResolveScript as dvr  # Resolve's own module
    except ImportError:
        api = os.environ.get("RESOLVE_SCRIPT_API")
        if api:
            sys.path.append(os.path.join(api, "Modules"))
        import DaVinciResolveScript as dvr
    return dvr.scriptapp("Resolve")


def main():
    plan = json.load(open(sys.argv[1], encoding="utf-8"))
    try:
        resolve = connect()
    except Exception as e:  # module missing, fusionscript not loadable
        out({"ok": False, "error": "scripting_unavailable", "detail": str(e)}, 2)
    if resolve is None:
        out({"ok": False, "error": "not_reachable",
             "detail": "Resolve is not running, or Preferences > System > General > External scripting is not 'Local' (Studio only)"}, 2)
    info = {"product": resolve.GetProductName(), "version": resolve.GetVersionString()}
    if plan.get("probe"):
        out({"ok": True, "probe": info})
    pm = resolve.GetProjectManager()
    name = plan["project_name"]
    existing = pm.GetProjectListInCurrentFolder() or []
    if name in existing:
        out({"ok": False, "error": "project_exists", "detail": name, **info}, 3)
    previous = pm.GetCurrentProject()
    previous_name = previous.GetName() if previous else None
    project = pm.CreateProject(name)
    if not project:
        out({"ok": False, "error": "create_failed", "detail": name, **info}, 3)
    res = {"ok": True, "project": name, "previous_project": previous_name, **info,
           "settings": {}, "imported": 0, "placed": 0, "luts": 0, "cst": 0, "markers": 0,
           "warnings": [], "items": []}
    try:
        for k, v in [("timelineFrameRate", plan["fps"]),
                     ("timelinePlaybackFrameRate", plan["fps"]),
                     ("timelineResolutionWidth", str(plan["width"])),
                     ("timelineResolutionHeight", str(plan["height"])),
                     ("timelineDropFrameTimecode", "1" if plan["drop_frame"] else "0")]:
            res["settings"][k] = bool(project.SetSetting(k, v))
        if plan.get("color") == "cst":
            res["settings"]["colorScienceMode"] = bool(
                project.SetSetting("colorScienceMode", "davinciYRGBColorManagedv2"))
        mp = project.GetMediaPool()
        paths = [c["path"] for c in plan["clips"]]
        imported = mp.ImportMedia(paths) or []
        res["imported"] = len(imported)
        by_path = {}
        for item in imported:
            p = item.GetClipProperty("File Path") or ""
            by_path[os.path.normcase(os.path.normpath(p))] = item
        mpis = []
        for c in plan["clips"]:
            mpi = by_path.get(os.path.normcase(os.path.normpath(c["path"])))
            if mpi is None:
                res["warnings"].append("not imported: " + c["path"])
            elif plan.get("color") == "cst" and c.get("input_color_space"):
                if mpi.SetClipProperty("Input Color Space", c["input_color_space"]):
                    res["cst"] += 1
                else:
                    res["warnings"].append("input colour space not set: " + c["path"])
            mpis.append(mpi)
        timeline = None
        if all(m is not None for m in mpis):
            timeline = mp.CreateEmptyTimeline(plan["timeline_name"])
            if timeline:
                project.SetCurrentTimeline(timeline)
                timeline.SetStartTimecode(plan["start_timecode"])
                infos = []
                for it in plan["items"]:
                    d = {"mediaPoolItem": mpis[it["clip"]],
                         "startFrame": it["src_in"], "endFrame": it["src_out"] - 1,
                         "recordFrame": it["record_frame"], "trackIndex": 1}
                    if not plan["clips"][it["clip"]]["has_audio"]:
                        d["mediaType"] = 1
                    infos.append(d)
                placed = mp.AppendToTimeline(infos) or []
                res["placed"] = len([p for p in placed if p])
        if not timeline or res["placed"] != len(plan["items"]):
            # Fallback: let Resolve build the timeline from the FCPXML export.
            fcpxml = plan.get("fcpxml")
            if fcpxml:
                res["warnings"].append("AppendToTimeline placed %d of %d items; imported the FCPXML instead"
                                       % (res["placed"], len(plan["items"])))
                timeline = mp.ImportTimelineFromFile(fcpxml, {
                    "timelineName": plan["timeline_name"] + " (FCPXML)",
                    "importSourceClips": True})
                res["fallback"] = "fcpxml"
                if timeline:
                    project.SetCurrentTimeline(timeline)
        if not timeline:
            raise RuntimeError("no timeline could be created")
        video = timeline.GetItemListInTrack("video", 1) or []
        res["timeline"] = timeline.GetName()
        res["timeline_items"] = len(video)
        res["timeline_start"] = timeline.GetStartFrame()
        for i, ti in enumerate(video):
            entry = {"start": ti.GetStart(), "end": ti.GetEnd(),
                     "left_offset": ti.GetLeftOffset(), "duration": ti.GetDuration()}
            if i < len(plan["items"]):
                c = plan["clips"][plan["items"][i]["clip"]]
                lut = c.get("lut")
                if plan.get("color") == "lut" and lut:
                    ok = False
                    try:
                        ok = bool(ti.SetLUT(1, lut))
                    except Exception:
                        ok = False
                    if not ok:
                        try:
                            ok = bool(ti.GetNodeGraph().SetLUT(1, lut))
                        except Exception:
                            ok = False
                    entry["lut"] = ok
                    res["luts"] += 1 if ok else 0
                    if not ok:
                        res["warnings"].append("LUT not applied to item %d" % (i + 1))
            res["items"].append(entry)
        start = timeline.GetStartFrame()
        for m in plan["markers"]:
            if timeline.AddMarker(m["frame"], m["color"], m["name"], m["note"], m["duration"], m.get("custom", "")):
                res["markers"] += 1
        res["saved"] = bool(pm.SaveProject())
    except Exception as e:
        res["ok"] = False
        res["error"] = "failed"
        res["detail"] = "".join(traceback.format_exception_only(type(e), e)).strip()
    if plan.get("cleanup"):
        # Test only: close the throwaway project and delete it. Nothing else is touched.
        closed = bool(pm.CloseProject(project))
        res["cleanup"] = {"closed": closed, "deleted": bool(pm.DeleteProject(name)) if closed else False}
    out(res, 0 if res["ok"] else 4)


if __name__ == "__main__":
    main()
