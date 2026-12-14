// One day on a horizontal time-of-day axis (P3-T5): clips at their real time (overlaps in
// lanes), events as bands, gaps marked, the day summary on top. Hovering a clip shows what
// is said / seen at that moment; clicking opens the viewer there. At "Fit" the whole day
// spans the width of the panel; zooming keeps the middle of the view in place.
import { useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ColorProfile, DayView, LibraryClip, LineRow, SegmentRow } from "../api";
import { fmtDuration, fmtTimeOfDay, PROFILE_LABEL } from "../format";
import { useMedia } from "../media";
import { Sprite } from "../library/Sprite";
import { DayStory } from "./DayStory";
import { hourTicks, layoutDay, type PlacedClip } from "./timelineLayout";
import "./DayTimeline.css";

interface Props {
  day: DayView;
  onOpen: (clip: LibraryClip, t?: number) => void;
}

interface Hover {
  placed: PlacedClip;
  t: number; // seconds into the clip
  x: number;
  top: number;
  bottom: number;
}

/** Space left and right of the day's range, so the first and last labels are not cut. */
const EDGE = 24;
/** Half the hover card's width plus a margin: keeps the card inside the window. */
const CARD_HALF = 138;
/** Roughly the tallest hover card: below the clip if it fits, else above. */
const CARD_HEIGHT = 250;
const MAX_ZOOM = 256;
/** Narrowest clip block (px) that still shows its start time. */
const LABEL_MIN = 40;
/** Narrowest gap (px) that still shows its length. */
const GAP_LABEL_MIN = 64;
const PROFILE_ORDER: ColorProfile[] = ["dlog", "dlog2", "hlg", "rec709", "unknown"];

function hhmm(s: number): string {
  const h = Math.floor(s / 3600) % 24;
  const m = Math.floor((s % 3600) / 60);
  return `${String(h).padStart(2, "0")}:${String(m).padStart(2, "0")}`;
}

function at<T extends { clipId: number; t0: number; t1: number }>(
  rows: T[],
  clipId: number,
  t: number,
): T | undefined {
  return rows.find((r) => r.clipId === clipId && r.t0 <= t && t < r.t1);
}

export function DayTimeline({ day, onOpen }: Props) {
  const { spriteFor } = useMedia();
  const layout = useMemo(() => layoutDay(day.clips, day.events), [day]);
  const [zoom, setZoom] = useState(1);
  const [fitW, setFitW] = useState(0);
  const [hover, setHover] = useState<Hover | null>(null);
  const scroller = useRef<HTMLDivElement>(null);
  /** Where the middle of the view was (0..1 of the track) before the last zoom step. */
  const centre = useRef<number | null>(null);
  const span = Math.max(1, layout.to - layout.from);
  // Base scale: the whole day fits the panel; zoom multiplies.
  const pxPerS = (Math.max(320, (fitW || 1000) - 2 * EDGE) / span) * zoom;
  const width = span * pxPerS + 2 * EDGE;
  const x = (s: number) => EDGE + (s - layout.from) * pxPerS;
  const ticks = useMemo(() => hourTicks(layout.from, layout.to), [layout]);
  const profiles = useMemo(
    () => PROFILE_ORDER.filter((p) => day.clips.some((c) => c.colorProfile === p)),
    [day],
  );

  useLayoutEffect(() => {
    const el = scroller.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setFitW(el.clientWidth));
    ro.observe(el);
    setFitW(el.clientWidth);
    return () => ro.disconnect();
  }, []);

  useLayoutEffect(() => {
    const el = scroller.current;
    if (!el || centre.current == null) return;
    el.scrollLeft = centre.current * el.scrollWidth - el.clientWidth / 2;
    centre.current = null;
  }, [zoom]);

  const zoomTo = (z: number) => {
    const el = scroller.current;
    if (el && el.scrollWidth > 0) {
      centre.current = (el.scrollLeft + el.clientWidth / 2) / el.scrollWidth;
    }
    setHover(null);
    setZoom(Math.max(1, Math.min(MAX_ZOOM, z)));
  };

  const hoverLine: LineRow | undefined = hover
    ? at(day.lines, hover.placed.clip.id, hover.t)
    : undefined;
  const hoverSeg: SegmentRow | undefined = hover
    ? at(day.segments, hover.placed.clip.id, hover.t)
    : undefined;
  const above = hover != null && hover.bottom + CARD_HEIGHT > window.innerHeight;

  return (
    <div className="day-timeline">
      {day.summary && <p className="day-timeline__summary">{day.summary}</p>}
      <div className="day-timeline__toolbar">
        <span className="day-timeline__stats">
          {day.clips.length} clip{day.clips.length === 1 ? "" : "s"} ·{" "}
          {fmtDuration(day.clips.reduce((s, c) => s + (c.durationS ?? 0), 0))}
          {layout.lanes > 1 && ` · ${layout.lanes} overlapping lanes`}
        </span>
        <span className="day-timeline__legend" aria-label="Colour profiles on this day">
          {profiles.map((p) => (
            <span key={p} className={`day-timeline__key day-timeline__key--${p}`}>
              {PROFILE_LABEL[p]}
            </span>
          ))}
        </span>
        <div className="day-timeline__zoom" role="group" aria-label="Zoom">
          <button
            onClick={() => zoomTo(zoom / 2)}
            disabled={zoom <= 1}
            aria-label="Zoom out"
            title="Zoom out"
          >
            −
          </button>
          <button
            className="day-timeline__zoom-level"
            onClick={() => zoomTo(1)}
            disabled={zoom === 1}
            title="Fit the whole day"
          >
            {zoom === 1 ? "Fit" : `${zoom}×`}
          </button>
          <button
            onClick={() => zoomTo(zoom * 2)}
            disabled={zoom >= MAX_ZOOM}
            aria-label="Zoom in"
            title="Zoom in"
          >
            +
          </button>
        </div>
      </div>
      <div className="day-timeline__scroller" ref={scroller} onScroll={() => setHover(null)}>
        <div
          className="day-timeline__track"
          style={{ width, "--lanes": layout.lanes } as React.CSSProperties}
        >
          <div className="day-timeline__axis">
            {ticks.map((t) => (
              <span key={t} className="day-timeline__tick" style={{ left: x(t) }}>
                {hhmm(t)}
              </span>
            ))}
          </div>
          <div className="day-timeline__lanes">
            {ticks.map((t) => (
              <span key={t} className="day-timeline__gridline" style={{ left: x(t) }} />
            ))}
            {/* Gaps first: the event band and its title draw over the gap hatch. */}
            {layout.gaps.map((g) => (
              <div
                key={g.start}
                className="day-timeline__gap"
                style={{ left: x(g.start), width: (g.end - g.start) * pxPerS }}
              >
                {(g.end - g.start) * pxPerS >= GAP_LABEL_MIN && (
                  <span>{fmtDuration(g.end - g.start)} gap</span>
                )}
              </div>
            ))}
            {layout.bands.map((b) => (
              <div
                key={b.event.id}
                className="day-timeline__band"
                style={{ left: x(b.start), width: Math.max(2, (b.end - b.start) * pxPerS) }}
                title={b.event.summary ?? undefined}
              >
                <span className="day-timeline__band-title">{b.event.title}</span>
              </div>
            ))}
            {layout.clips.map((p) => (
              <button
                key={p.clip.id}
                className={`day-timeline__clip day-timeline__clip--${p.clip.colorProfile}`}
                style={
                  {
                    left: x(p.start),
                    width: Math.max(6, (p.end - p.start) * pxPerS),
                    "--lane": p.lane,
                  } as React.CSSProperties
                }
                onMouseMove={(e) => {
                  const r = e.currentTarget.getBoundingClientRect();
                  const f = Math.max(0, Math.min(1, (e.clientX - r.left) / r.width));
                  setHover({
                    placed: p,
                    t: f * (p.end - p.start),
                    x: e.clientX,
                    top: r.top,
                    bottom: r.bottom,
                  });
                }}
                onMouseLeave={() => setHover(null)}
                onClick={(e) => {
                  const r = e.currentTarget.getBoundingClientRect();
                  // Keyboard activation (no pointer position) opens the clip at its start.
                  const f =
                    e.detail === 0 ? 0 : Math.max(0, Math.min(1, (e.clientX - r.left) / r.width));
                  onOpen(p.clip, f * (p.end - p.start));
                }}
                aria-label={`${p.clip.originalName} at ${fmtTimeOfDay(p.clip.startUtc, p.clip.tzOffsetMin)}`}
              >
                {(p.end - p.start) * pxPerS >= LABEL_MIN && (
                  <span className="day-timeline__clip-label">
                    {fmtTimeOfDay(p.clip.startUtc, p.clip.tzOffsetMin)}
                  </span>
                )}
              </button>
            ))}
          </div>
        </div>
      </div>
      <DayStory day={day} onOpen={onOpen} />
      {hover && (
        <div
          className={`day-timeline__hover${above ? " day-timeline__hover--above" : ""}`}
          style={{
            left: Math.max(CARD_HALF, Math.min(window.innerWidth - CARD_HALF, hover.x)),
            top: above ? hover.top - 6 : hover.bottom + 6,
          }}
        >
          <div className="day-timeline__hover-thumb">
            <Sprite
              url={spriteFor(hover.placed.clip)}
              thumbs={hover.placed.clip.thumbs}
              index={
                hover.placed.clip.thumbs
                  ? Math.floor(
                      (hover.t / Math.max(0.001, hover.placed.end - hover.placed.start)) *
                        hover.placed.clip.thumbs.count,
                    )
                  : undefined
              }
            />
          </div>
          <div className="day-timeline__hover-title">
            {fmtTimeOfDay(hover.placed.clip.startUtc, hover.placed.clip.tzOffsetMin)} ·{" "}
            {fmtDuration(hover.placed.clip.durationS)} ·{" "}
            {PROFILE_LABEL[hover.placed.clip.colorProfile]}
          </div>
          <div className="day-timeline__hover-name">{hover.placed.clip.originalName}</div>
          {hoverSeg?.caption && (
            <div className="day-timeline__hover-caption">{hoverSeg.caption}</div>
          )}
          {hoverLine && (
            <div className="day-timeline__hover-line">
              {hoverLine.speaker && <b>{hoverLine.speaker}: </b>}
              {hoverLine.text}
            </div>
          )}
          {!hoverSeg && !hoverLine && (
            <div className="day-timeline__hover-none">No transcript or captions yet.</div>
          )}
        </div>
      )}
    </div>
  );
}
