// Clip detail (P3-T6): the viewer plus a side panel with metadata, the colour-profile
// override, scenes, transcript (click to seek), people, rating/tags/collections (P8-T3),
// backup state and actions.
// Esc goes back; [ and ] step through the clips of the list it was opened from.
import { useCallback, useEffect, useRef, useState } from "react";
import { api, type ClipDetail, type LibraryClip, type SegmentRow } from "../api";
import { Sprite } from "../library/Sprite";
import { useMedia } from "../media";
import { tileAt } from "../search/searchLogic";
import { Viewer, type ViewerController } from "../viewer/Viewer";
import { BackupFiles } from "./BackupFiles";
import { MetadataPanel } from "./MetadataPanel";
import { SpeakersPanel } from "./SpeakersPanel";
import { CastPanel } from "./CastPanel";
import { CurationPanel } from "./CurationPanel";
import { ProfileControl } from "./ProfileControl";
import { TimedList } from "./TimedList";
import "./ClipDetailPage.css";

/** A scene row: its caption, then a quiet line with "Highlight" (the VLM marked it notable)
 * and the tags (P5-T3). */
function sceneLabel(s: SegmentRow) {
  let tags: string[];
  try {
    tags = s.tagsJson ? (JSON.parse(s.tagsJson) as string[]) : [];
  } catch {
    tags = [];
  }
  return (
    <span className="scene-row">
      {s.caption ? (
        <span className="scene-row__caption">{s.caption}</span>
      ) : (
        <span className="scene-row__caption scene-row__caption--none">Not captioned yet</span>
      )}
      {(s.notable || tags.length > 0) && (
        <span className="scene-row__tags" title={tags.length ? tags.join(", ") : undefined}>
          {s.notable && (
            <span className="scene-row__notable" title="Picked as a highlight of the day">
              <svg viewBox="0 0 12 12" width="10" height="10" aria-hidden="true">
                <path
                  d="M6 .8l1.6 3.3 3.6.5-2.6 2.5.6 3.6L6 9l-3.2 1.7.6-3.6L.8 4.6l3.6-.5z"
                  fill="currentColor"
                />
              </svg>
              Highlight
            </span>
          )}
          {tags.join(" · ")}
        </span>
      )}
    </span>
  );
}

interface Props {
  clip: LibraryClip;
  startAt?: number;
  onBack: () => void;
  onStep: (delta: number) => void;
  onChanged: (id: number) => void;
  /** Open a person's page (P6). */
  onPerson?: (id: number) => void;
}

export function ClipDetailPage({ clip, startAt, onBack, onStep, onChanged, onPerson }: Props) {
  const { access, looks, spriteFor } = useMedia();
  const [detail, setDetail] = useState<ClipDetail | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [now, setNow] = useState(0);
  const viewer = useRef<ViewerController | null>(null);

  const load = useCallback(async () => {
    try {
      setDetail(await api.clipDetail(clip.id));
    } catch (e) {
      setError(String(e));
    }
  }, [clip.id]);

  useEffect(() => {
    // State is set after the await, not synchronously in the effect.
    void (async () => {
      await load();
    })();
  }, [load]);

  // Audio stages finishing for this clip (P4) change its transcript, speakers and setup.
  useEffect(() => {
    const sub = api.onJobEvent((ev) => {
      if (
        ev.clipId === clip.id &&
        ev.state === "done" &&
        ["audio", "transcribe", "diarize", "voices", "faces", "people"].includes(ev.kind)
      ) {
        void load();
      }
    });
    return () => {
      void sub.then((f) => f());
    };
  }, [clip.id, load]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const t = e.target as HTMLElement | null;
      if (t && (t.tagName === "INPUT" || t.tagName === "SELECT" || t.tagName === "TEXTAREA"))
        return;
      if (e.key === "Escape") onBack();
      else if (e.key === "]") onStep(1);
      else if (e.key === "[") onStep(-1);
      else return;
      e.preventDefault();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onBack, onStep]);

  const act = (p: Promise<unknown>) =>
    p.then(() => setError(null)).catch((e) => setError(String(e)));

  return (
    <div className="clip-detail">
      <div className="clip-detail__main">
        <div className="clip-detail__nav">
          <button onClick={onBack} title="Back (Esc)">
            ← Back
          </button>
          <div className="clip-detail__step" role="group" aria-label="Step through clips">
            <button onClick={() => onStep(-1)} title="Previous clip ([)" aria-label="Previous clip">
              ‹
            </button>
            <button onClick={() => onStep(1)} title="Next clip (])" aria-label="Next clip">
              ›
            </button>
          </div>
          <h2 className="clip-detail__title" title={clip.originalName}>
            {clip.originalName}
          </h2>
        </div>
        {access && (
          <Viewer
            key={`${clip.id}:${clip.playable}:${clip.proxyRev ?? ""}`}
            clip={clip}
            access={access}
            looks={looks}
            startAt={startAt}
            autoPlay={startAt != null}
            onTime={setNow}
            controller={viewer}
          />
        )}
        {error && (
          <p className="alert" role="alert">
            {error}
          </p>
        )}
        <div className="clip-detail__lists">
          <TimedList
            title="Transcript"
            empty={
              !detail?.transcript
                ? "Not transcribed yet."
                : detail.audio?.setup === "none"
                  ? "No audio."
                  : "Nothing was said."
            }
            rows={(detail?.lines ?? []).map((l) => ({
              t0: l.t0,
              t1: l.t1,
              label: `${l.speaker ? `${l.speaker}: ` : ""}${l.text}${l.lowConf ? " (?)" : ""}`,
            }))}
            now={now}
            onSeek={(t) => viewer.current?.seek(t)}
          />
          <TimedList
            title="Scenes"
            empty="No scenes yet."
            rows={(detail?.segments ?? []).map((s) => ({
              t0: s.t0,
              t1: s.t1,
              label: sceneLabel(s),
              // The sprite tile nearest the middle of the scene (about one tile a second).
              thumb: clip.thumbs ? (
                <Sprite
                  url={spriteFor(clip)}
                  thumbs={clip.thumbs}
                  index={tileAt(clip.thumbs, (s.t0 + s.t1) / 2)}
                />
              ) : undefined,
            }))}
            now={now}
            onSeek={(t) => viewer.current?.seek(t)}
          />
        </div>
      </div>
      <aside className="clip-detail__panel">
        <ProfileControl
          clip={clip}
          onSet={(p) =>
            act(
              api.setColorProfile(clip.id, p).then(() => {
                onChanged(clip.id);
                return load();
              }),
            )
          }
        />
        {detail && <SpeakersPanel detail={detail} />}
        {detail && (
          <CastPanel detail={detail} onSeek={(t) => viewer.current?.seek(t)} onPerson={onPerson} />
        )}
        <CurationPanel key={clip.id} clipId={clip.id} onError={setError} />
        <section className="panel-section">
          <h3>Actions</h3>
          {clip.originalState === "evicted" && (
            <p className="muted">
              The original is in the backup only: download it (Backup, below) to open it.
            </p>
          )}
          <div className="clip-detail__actions">
            <button onClick={() => act(api.revealOriginal(clip.id))}>Reveal original</button>
            <button onClick={() => act(api.openInResolve(clip.id))}>Open in Resolve</button>
            <button onClick={() => act(api.openOriginal(clip.id))}>Open in external player</button>
          </div>
        </section>
        {!detail && !error && (
          <section className="panel-section" role="status" aria-label="Loading clip details">
            <h3>Metadata</h3>
            <div className="clip-detail__loading">
              {Array.from({ length: 6 }, (_, i) => (
                <div key={i} className="skeleton" />
              ))}
            </div>
          </section>
        )}
        {detail && <MetadataPanel detail={detail} />}
        {detail && (
          <BackupFiles
            detail={detail}
            onChanged={() => {
              void load();
              onChanged(clip.id);
            }}
            onError={setError}
          />
        )}
      </aside>
    </div>
  );
}
