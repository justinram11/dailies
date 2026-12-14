# A stand-in for DaVinci Resolve's scripting module (tests only, P11-T3): the subset of
# the API resolve_bridge.py calls, with the documented semantics, recording what was done
# in the JSON file named by $FAKE_RESOLVE_LOG. $FAKE_RESOLVE_MODE = "down" makes
# scriptapp() return None (Resolve not running / external scripting off); "existing"
# pre-creates a project with the plan's name.
import json
import os

LOG = os.environ.get("FAKE_RESOLVE_LOG")
MODE = os.environ.get("FAKE_RESOLVE_MODE", "")
STATE = {"projects": ["Pocket 4P Grade Test"], "current": "Pocket 4P Grade Test", "calls": []}


def log(*a):
    STATE["calls"].append([str(x) for x in a])
    if LOG:
        with open(LOG, "w", encoding="utf-8") as f:
            json.dump(STATE, f)


class MediaPoolItem:
    def __init__(self, path):
        self.path = path
        self.props = {"File Path": path}

    def GetClipProperty(self, k):
        return self.props.get(k)

    def SetClipProperty(self, k, v):
        log("SetClipProperty", os.path.basename(self.path), k, v)
        self.props[k] = v
        return True


class TimelineItem:
    def __init__(self, mpi, start, end, rec):
        self.mpi, self.s, self.e, self.rec = mpi, start, end, rec
        self.lut = None

    def GetStart(self):
        return self.rec

    def GetEnd(self):
        return self.rec + (self.e - self.s + 1)

    def GetLeftOffset(self):
        return self.s

    def GetDuration(self):
        return self.e - self.s + 1

    def SetLUT(self, node, path):
        log("SetLUT", os.path.basename(self.mpi.path), node, os.path.basename(path))
        self.lut = path
        return os.path.isfile(path)


class Timeline:
    def __init__(self, name):
        self.name = name
        self.items = []
        self.markers = {}
        self.start_tc = "01:00:00:00"
        self.start = 86400

    def GetName(self):
        return self.name

    def SetStartTimecode(self, tc):
        log("SetStartTimecode", tc)
        self.start_tc = tc
        return True

    def GetStartFrame(self):
        return self.start

    def GetItemListInTrack(self, kind, idx):
        return list(self.items) if kind == "video" and idx == 1 else []

    def AddMarker(self, frame, color, name, note, duration, custom=""):
        if frame in self.markers or color not in ("Blue", "Green", "Red"):
            return False
        self.markers[frame] = (color, name, duration)
        log("AddMarker", frame, color, duration)
        return True


class MediaPool:
    def __init__(self, project):
        self.project = project
        self.items = []

    def ImportMedia(self, paths):
        log("ImportMedia", len(paths))
        out = [MediaPoolItem(p) for p in paths if os.path.isfile(p)]
        self.items.extend(out)
        return out

    def CreateEmptyTimeline(self, name):
        log("CreateEmptyTimeline", name)
        t = Timeline(name)
        self.project.timelines.append(t)
        return t

    def AppendToTimeline(self, infos):
        t = self.project.current_timeline
        out = []
        for d in infos:
            ti = TimelineItem(d["mediaPoolItem"], d["startFrame"], d["endFrame"], d["recordFrame"])
            t.items.append(ti)
            out.append(ti)
            log("Append", os.path.basename(d["mediaPoolItem"].path), d["startFrame"], d["endFrame"],
                d["recordFrame"], d.get("mediaType", "both"))
        return out

    def ImportTimelineFromFile(self, path, opts):
        log("ImportTimelineFromFile", path)
        return None


class Project:
    def __init__(self, name):
        self.name = name
        self.settings = {}
        self.timelines = []
        self.current_timeline = None
        self.pool = MediaPool(self)

    def GetName(self):
        return self.name

    def SetSetting(self, k, v):
        log("SetSetting", k, v)
        self.settings[k] = v
        return True

    def GetMediaPool(self):
        return self.pool

    def SetCurrentTimeline(self, t):
        self.current_timeline = t
        return True


class ProjectManager:
    def __init__(self):
        self.open = Project(STATE["current"])

    def GetProjectListInCurrentFolder(self):
        return list(STATE["projects"])

    def GetCurrentProject(self):
        return self.open

    def CreateProject(self, name):
        if name in STATE["projects"]:
            return None
        STATE["projects"].append(name)
        STATE["current"] = name
        log("CreateProject", name)
        self.open = Project(name)
        return self.open

    def SaveProject(self):
        log("SaveProject", self.open.name)
        return True

    def CloseProject(self, p):
        log("CloseProject", p.name)
        STATE["current"] = "Untitled Project"
        self.open = Project("Untitled Project")
        return True

    def DeleteProject(self, name):
        if name == STATE["current"] or name not in STATE["projects"]:
            return False
        STATE["projects"].remove(name)
        log("DeleteProject", name)
        return True


class Resolve:
    def __init__(self):
        self.pm = ProjectManager()

    def GetProductName(self):
        return "DaVinci Resolve Studio (fake)"

    def GetVersionString(self):
        return "21.1.2.10"

    def GetProjectManager(self):
        return self.pm


def scriptapp(name):
    if MODE == "down":
        return None
    if MODE == "existing" and LOG and os.path.exists(LOG + ".name"):
        STATE["projects"].append(open(LOG + ".name", encoding="utf-8").read())
    return Resolve()
