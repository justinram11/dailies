// App shell: top bar with the three views (Library grid, Days timeline, Status), the
// global search (P7-T3) and the import indicator (every page), and the clip detail page on top of whichever view opened it (its
// tab stays marked as current, and clicking it goes back to the view). A search result
// opens the detail page with the viewer at the moment.
import { lazy, Suspense, useCallback, useEffect, useMemo, useState } from "react";
import { api, inTauri, spriteUrl, type LibraryClip, type LooksView, type MediaAccess } from "./api";
import { ClipDetailPage } from "./detail/ClipDetailPage";
import { RecentlyDeletedPage } from "./clips/RecentlyDeletedPage";
import { LibraryPage } from "./library/LibraryPage";
import { useLibrary } from "./library/useLibrary";
import { MediaContext, type MediaCtx } from "./media";
import { SearchBar } from "./search/SearchBar";
import { ImportIndicator } from "./status/ImportIndicator";
import { StatusPage } from "./status/StatusPage";
import { PeoplePage } from "./people/PeoplePage";
import { PersonPage } from "./people/PersonPage";
import { SequencesPage } from "./sequences/SequencesPage";
import { DayPage } from "./timeline/DayPage";
import { SettingsPage, type SettingsSection } from "./settings/SettingsPage";
import { settingsApi } from "./settings/settingsApi";
import { FirstRunWizard } from "./setup/FirstRunWizard";
import "./App.css";

const ViewerSelftest = lazy(() => import("./selftest/ViewerSelftest"));

/** "deleted" (Recently deleted) is reached from the Library page; its tab stays current. */
type View = "library" | "deleted" | "days" | "people" | "sequences" | "status" | "settings";

interface Open {
  clip: LibraryClip;
  t?: number;
  /** The list it was opened from, for previous/next. */
  list: LibraryClip[];
}

const HEVC = 'video/mp4; codecs="hvc1.2.4.L120.B0"';

export function App() {
  const [view, setView] = useState<View>("library");
  const [access, setAccess] = useState<MediaAccess | null>(null);
  const [looks, setLooks] = useState<LooksView | null>(null);
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [day, setDay] = useState<string | null>(null);
  const [open, setOpen] = useState<Open | null>(null);
  /** The person page shown in the People view (P6). */
  const [person, setPerson] = useState<number | null>(null);
  const { clips, error, reload, refreshClip } = useLibrary();
  const [settingsSection, setSettingsSection] = useState<SettingsSection>("general");
  /** First-run wizard (P10-T1). */
  const [wizard, setWizard] = useState(false);

  useEffect(() => {
    void (async () => {
      try {
        const s = await settingsApi.setupState();
        if (s.showWizard) setWizard(true);
      } catch {
        /* an older service without setup state: no wizard */
      }
    })();
    // The service restarted (setup finished, library folder changed, restore): new media
    // token, maybe another library.
    const un = api.onLibraryReplaced(() => {
      void (async () => {
        setAccess(await api.mediaAccess());
        setLooks(await api.looks());
        await reload();
      })();
    });
    return () => void un.then((f) => f());
  }, [reload]);

  useEffect(() => {
    void (async () => {
      const a = await api.mediaAccess();
      setAccess(a);
      // The M1 media self-test runs on the Status page.
      if (a.selftest) setView("status");
      setLooks(await api.looks());
      if (inTauri) {
        // D24: HEVC proxies unless this webview can't decode them.
        const hevc = document.createElement("video").canPlayType(HEVC) !== "";
        await api.reportCodecSupport(hevc).catch(() => {});
      }
    })();
  }, []);

  const media: MediaCtx = useMemo(
    () => ({
      access,
      looks,
      spriteFor: (c: LibraryClip) => (access ? spriteUrl(access, c) : null),
    }),
    [access, looks],
  );

  const openClip = useCallback((clip: LibraryClip, t?: number, list?: LibraryClip[]) => {
    setSelectedId(clip.id);
    setOpen({ clip, t, list: list ?? [clip] });
  }, []);

  // People pages open clips by id (the library list has them).
  const openClipById = useCallback(
    (id: number, t?: number) => {
      const c = clips?.find((x) => x.id === id);
      if (c) openClip(c, t);
    },
    [clips, openClip],
  );

  // Keep the open clip current when the library refreshes (proxy/thumbs finished).
  const openClipLive = useMemo(() => {
    if (!open) return null;
    return clips?.find((c) => c.id === open.clip.id) ?? open.clip;
  }, [open, clips]);

  const step = useCallback(
    (d: number) => {
      if (!open) return;
      const i = open.list.findIndex((c) => c.id === open.clip.id);
      const next = open.list[i + d];
      if (next) {
        setSelectedId(next.id);
        setOpen({ ...open, clip: next, t: undefined });
      }
    },
    [open],
  );

  return (
    <MediaContext.Provider value={media}>
      <div className="app">
        <header className="app__bar">
          <span className="app__name">Dailies</span>
          <nav className="app__tabs" aria-label="Views">
            {(["library", "days", "people", "sequences", "status", "settings"] as const).map(
              (v) => (
                <button
                  key={v}
                  className="app__tab"
                  aria-current={
                    view === v || (v === "library" && view === "deleted") ? "page" : undefined
                  }
                  onClick={() => {
                    setOpen(null);
                    setView(v);
                    if (v === "people") setPerson(null);
                  }}
                >
                  {v === "library"
                    ? "Library"
                    : v === "days"
                      ? "Days"
                      : v === "people"
                        ? "People"
                        : v === "sequences"
                          ? "Sequences"
                          : v === "status"
                            ? "Status"
                            : "Settings"}
                </button>
              ),
            )}
          </nav>
          <SearchBar clips={clips} onOpen={openClip} onChanged={() => void reload()} />
          {!inTauri && <span className="app__note">Browser preview · synthetic data</span>}
          <ImportIndicator
            onOpenStatus={() => {
              setOpen(null);
              setView("status");
            }}
          />
        </header>
        <main className="app__main">
          {open && openClipLive ? (
            <ClipDetailPage
              clip={openClipLive}
              startAt={open.t}
              onBack={() => setOpen(null)}
              onStep={step}
              onChanged={(id) => {
                void refreshClip(id);
                void api.looks().then(setLooks);
              }}
              onPerson={(id) => {
                setOpen(null);
                setView("people");
                setPerson(id);
              }}
            />
          ) : view === "library" ? (
            <LibraryPage
              clips={clips}
              error={error}
              selectedId={selectedId}
              onSelect={(c) => setSelectedId(c.id)}
              onOpen={openClip}
              onChanged={() => void reload()}
              onDeleted={() => setView("deleted")}
            />
          ) : view === "deleted" ? (
            <RecentlyDeletedPage
              onBack={() => setView("library")}
              onChanged={() => void reload()}
            />
          ) : view === "days" ? (
            <DayPage clips={clips} date={day} onDate={setDay} onOpen={openClip} />
          ) : view === "people" ? (
            person != null ? (
              <PersonPage
                key={person}
                personId={person}
                onBack={() => setPerson(null)}
                onPerson={setPerson}
                onOpenClip={openClipById}
              />
            ) : (
              <PeoplePage onPerson={setPerson} onOpenClip={openClipById} />
            )
          ) : view === "sequences" ? (
            <SequencesPage onOpenClip={openClipById} />
          ) : view === "status" ? (
            <StatusPage
              onOpenSettings={(s) => {
                setSettingsSection(s);
                setView("settings");
              }}
            />
          ) : (
            <SettingsPage
              section={settingsSection}
              onSection={setSettingsSection}
              onRunSetup={() => setWizard(true)}
            />
          )}
        </main>
        {wizard && <FirstRunWizard onDone={() => setWizard(false)} />}
        {access?.selftestViewer && clips && (
          <Suspense fallback={null}>
            <ViewerSelftest clips={clips} onDone={() => void reload()} />
          </Suspense>
        )}
      </div>
    </MediaContext.Provider>
  );
}
