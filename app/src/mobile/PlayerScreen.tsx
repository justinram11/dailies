// Player (P12-T5): the proxy drawn through the WebGL LUT canvas (the same renderer and
// tetrahedral shader as the desktop viewer), a look toggle for log clips, a scrub bar with
// sprite previews, in/out handles, swipe for the next clip, and the export sheet.
//
// The <video> stays laid out under the canvas (inline, `playsinline`): native fullscreen
// would show the flat log picture, so landscape fills the screen with the canvas instead.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { Look } from "../api";
import { fmtDate, fmtTimecode, fmtTimeOfDay, isLog, PROFILE_LABEL } from "../format";
import { Sprite } from "../library/Sprite";
import { loadCube } from "../viewer/cube";
import { LutRenderer, type RenderOptions } from "../viewer/lutRenderer";
import type { LibraryClip, LooksView } from "./api";
import { playUrl, spriteUrl } from "./api";
import { usePhone } from "./context";
import { dayCache } from "./dayCache";
import { ExportSheet } from "./ExportSheet";
import { useLoad } from "./hooks";
import { initialLook, LOOK_LABEL, lookChoices, tileAt, type Range } from "./logic";
import { back, go } from "./router";
import { Icon, Problem, Spinner } from "./ui";

export function PlayerScreen({ id, startAt }: { id: number; startAt: number | null }) {
  const { backend, looks } = usePhone();
  const bundle = useLoad(() => backend.clip(id), [backend, id]);
  const clip = bundle.data?.clip ?? null;

  // Neighbours in the day, for swipe (the day screen usually loaded it already).
  const date = clip?.localDate ?? null;
  const [fetched, setFetched] = useState<{ date: string; clips: LibraryClip[] } | null>(null);
  useEffect(() => {
    if (!date || dayCache.has(date)) return;
    let live = true;
    backend
      .day(date)
      .then((d) => {
        dayCache.set(date, d);
        if (live) setFetched({ date, clips: d.clips });
      })
      .catch(() => {});
    return () => {
      live = false;
    };
  }, [backend, date]);
  const dayClips = date
    ? (dayCache.get(date)?.clips ?? (fetched?.date === date ? fetched.clips : null))
    : null;
  const idx = dayClips?.findIndex((c) => c.id === id) ?? -1;
  const prev = idx > 0 ? dayClips![idx - 1] : undefined;
  const next = idx >= 0 && dayClips && idx < dayClips.length - 1 ? dayClips[idx + 1] : undefined;

  const close = () => back(date ? { name: "day", date } : { name: "days" });

  if (bundle.error != null && !clip) {
    return (
      <div className="m-player m-player--message">
        <button className="m-icon-btn m-player__close" onClick={close} aria-label="Back">
          <Icon name="back" />
        </button>
        <Problem error={bundle.error} onRetry={() => void bundle.reload()} />
      </div>
    );
  }
  if (!clip) {
    return (
      <div className="m-player m-player--message">
        <Spinner />
      </div>
    );
  }
  return (
    <Player
      clip={clip}
      looks={looks}
      startAt={startAt}
      onClose={close}
      onPrev={prev ? () => go({ name: "clip", id: prev.id, t: null }, true) : undefined}
      onNext={next ? () => go({ name: "clip", id: next.id, t: null }, true) : undefined}
      position={idx >= 0 && dayClips ? `${idx + 1} of ${dayClips.length}` : null}
      spriteFor={(c) => spriteUrl(backend, c)}
      src={playUrl(backend, clip)}
      lutUrl={(name) => backend.mediaUrl("luts", name)}
    />
  );
}

interface PlayerProps {
  clip: LibraryClip;
  looks: LooksView | null;
  startAt: number | null;
  src: string | null;
  onClose: () => void;
  onPrev?: () => void;
  onNext?: () => void;
  position: string | null;
  spriteFor: (c: LibraryClip) => string | null;
  lutUrl: (name: string) => string;
}

function Player({
  clip,
  looks,
  startAt,
  src,
  onClose,
  onPrev,
  onNext,
  position,
  spriteFor,
  lutUrl,
}: PlayerProps) {
  const videoRef = useRef<HTMLVideoElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const rendererRef = useRef<LutRenderer | null>(null);
  const choices = useMemo(() => lookChoices(clip, looks), [clip, looks]);
  const [look, setLook] = useState<Look>(() => initialLook(clip, looks));
  const lutFile =
    look !== "off" && isLog(clip.colorProfile)
      ? (looks?.resolved[clip.colorProfile]?.[look] ?? null)
      : null;
  const [glFailed, setGlFailed] = useState<string | null>(null);
  const [lutReady, setLutReady] = useState<string | null>(null);
  const [playing, setPlaying] = useState(false);
  const [time, setTime] = useState(startAt ?? 0);
  const [duration, setDuration] = useState(clip.durationS ?? 0);
  const [error, setError] = useState<string | null>(null);
  const [range, setRange] = useState<Range>({ t0: null, t1: null });
  const [scrub, setScrub] = useState<number | null>(null);
  const [sheet, setSheet] = useState(false);
  const [chrome, setChrome] = useState(true);
  const opts = useRef<RenderOptions>({ lutOn: false, exposure: 0, scope: "none", dither: true });

  const redraw = useCallback(() => {
    const v = videoRef.current;
    const r = rendererRef.current;
    if (v && r) r.draw(v, opts.current);
  }, []);

  useEffect(() => {
    opts.current = { ...opts.current, lutOn: !!lutFile && lutReady === lutFile };
    redraw();
  }, [lutFile, lutReady, redraw]);

  // Renderer; without WebGL2 the video itself is shown (flat).
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    try {
      rendererRef.current = new LutRenderer(canvas);
    } catch (e) {
      queueMicrotask(() => setGlFailed(String(e)));
    }
    return () => {
      rendererRef.current?.dispose();
      rendererRef.current = null;
    };
  }, []);

  useEffect(() => {
    if (!lutFile) return;
    let live = true;
    loadCube(lutUrl(lutFile))
      .then((cube) => {
        if (!live) return;
        rendererRef.current?.setLut(cube);
        setLutReady(lutFile);
      })
      .catch((e) => live && setError(`Couldn't load the look: ${String(e)}`));
    return () => {
      live = false;
    };
  }, [lutFile, lutUrl]);

  // Draw every presented frame (requestVideoFrameCallback: Safari 15.4+).
  useEffect(() => {
    const v = videoRef.current;
    if (!v) return;
    let stopped = false;
    let handle = 0;
    const rvfc = "requestVideoFrameCallback" in v;
    const onFrame = () => {
      if (stopped) return;
      redraw();
      handle = rvfc ? v.requestVideoFrameCallback(onFrame) : requestAnimationFrame(onFrame);
    };
    handle = rvfc ? v.requestVideoFrameCallback(onFrame) : requestAnimationFrame(onFrame);
    const once = () => redraw();
    v.addEventListener("seeked", once);
    v.addEventListener("loadeddata", once);
    return () => {
      stopped = true;
      if (rvfc) v.cancelVideoFrameCallback(handle);
      else cancelAnimationFrame(handle);
      v.removeEventListener("seeked", once);
      v.removeEventListener("loadeddata", once);
    };
  }, [redraw, src]);

  useEffect(() => {
    const v = videoRef.current;
    if (!v || !src) return;
    const onMeta = () => {
      setDuration(v.duration || clip.durationS || 0);
      if (startAt) v.currentTime = Math.min(startAt, Math.max(0, v.duration - 0.05));
    };
    const onTime = () => setTime(v.currentTime);
    const onPlay = () => setPlaying(true);
    const onPause = () => setPlaying(false);
    const onErr = () => setError(`This clip couldn't be played (error ${v.error?.code ?? "?"}).`);
    v.addEventListener("loadedmetadata", onMeta, { once: true });
    v.addEventListener("timeupdate", onTime);
    v.addEventListener("play", onPlay);
    v.addEventListener("pause", onPause);
    v.addEventListener("error", onErr);
    v.src = src;
    return () => {
      v.removeEventListener("loadedmetadata", onMeta);
      v.removeEventListener("timeupdate", onTime);
      v.removeEventListener("play", onPlay);
      v.removeEventListener("pause", onPause);
      v.removeEventListener("error", onErr);
      v.pause();
      v.removeAttribute("src");
      v.load();
    };
  }, [src, startAt, clip.durationS]);

  // Smooth playhead while playing (timeupdate is ~4 Hz).
  useEffect(() => {
    if (!playing) return;
    let h = 0;
    const tick = () => {
      const v = videoRef.current;
      if (v) setTime(v.currentTime);
      h = requestAnimationFrame(tick);
    };
    h = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(h);
  }, [playing]);

  // Landscape: the controls fade while playing; a tap brings them back.
  useEffect(() => {
    if (!playing || !chrome) return;
    const t = window.setTimeout(() => setChrome(false), 2500);
    return () => window.clearTimeout(t);
  }, [playing, chrome, time]);

  const toggle = () => {
    const v = videoRef.current;
    if (!v) return;
    if (v.paused) {
      if (range.t1 != null && v.currentTime >= range.t1 - 0.05) v.currentTime = range.t0 ?? 0;
      void v.play().catch((e) => setError(String(e)));
    } else v.pause();
  };

  const seek = (t: number) => {
    const v = videoRef.current;
    const c = Math.max(0, Math.min(duration || 0, t));
    setTime(c);
    if (!v) return;
    if ("fastSeek" in v && typeof v.fastSeek === "function" && scrub != null) v.fastSeek(c);
    else v.currentTime = c;
  };

  // Stop at the out point while playing a range.
  useEffect(() => {
    const v = videoRef.current;
    if (playing && v && range.t1 != null && time >= range.t1) {
      v.pause();
      v.currentTime = range.t1;
    }
  }, [time, playing, range.t1]);

  // Swipe left/right on the picture for the next/previous clip; tap to play or pause.
  const touch = useRef<{ x: number; y: number; t: number } | null>(null);
  const onStageDown = (e: React.PointerEvent) => {
    touch.current = { x: e.clientX, y: e.clientY, t: Date.now() };
  };
  const onStageUp = (e: React.PointerEvent) => {
    const s = touch.current;
    touch.current = null;
    if (!s) return;
    const dx = e.clientX - s.x;
    const dy = e.clientY - s.y;
    if (Math.abs(dx) > 60 && Math.abs(dx) > Math.abs(dy) * 1.5) {
      if (dx < 0) onNext?.();
      else onPrev?.();
      return;
    }
    if (Math.abs(dx) < 10 && Math.abs(dy) < 10) {
      if (!chrome) setChrome(true);
      else toggle();
    }
  };

  const shown = scrub ?? time;
  const portrait = (clip.proxyH ?? clip.height ?? 0) > (clip.proxyW ?? clip.width ?? 0);
  const t0 = range.t0 ?? 0;
  const t1 = range.t1 ?? duration;

  return (
    <div className={`m-player${chrome ? "" : " m-player--immersive"}`}>
      <div className="m-player__bar">
        <button className="m-icon-btn" onClick={onClose} aria-label="Back">
          <Icon name="back" />
        </button>
        <div className="m-player__title">
          <span>
            {clip.localDate ? fmtDate(clip.localDate) : "Unknown date"} ·{" "}
            {fmtTimeOfDay(clip.startUtc, clip.tzOffsetMin)}
          </span>
          <span className="m-player__sub">
            {PROFILE_LABEL[clip.colorProfile]}
            {position ? ` · ${position}` : ""}
          </span>
        </div>
        <span className="m-top__spacer" />
      </div>

      <div
        className={`m-player__stage${portrait ? " m-player__stage--portrait" : ""}`}
        onPointerDown={onStageDown}
        onPointerUp={onStageUp}
        onPointerCancel={() => (touch.current = null)}
      >
        <video
          ref={videoRef}
          className={`m-player__video${glFailed ? " m-player__video--shown" : ""}`}
          playsInline
          preload="metadata"
          disablePictureInPicture
          disableRemotePlayback
        />
        <canvas ref={canvasRef} className="m-player__canvas" hidden={!!glFailed} />
        {!src && <p className="m-player__msg">This clip has no preview yet. Try again later.</p>}
        {error && <p className="m-player__msg">{error}</p>}
        {src && !playing && !error && (
          <span className="m-player__big-play" aria-hidden="true">
            <Icon name="play" />
          </span>
        )}
        {onPrev && (
          <span className="m-player__edge m-player__edge--prev" aria-hidden="true">
            ‹
          </span>
        )}
        {onNext && (
          <span className="m-player__edge m-player__edge--next" aria-hidden="true">
            ›
          </span>
        )}
      </div>

      <div className="m-player__controls">
        <Scrubber
          clip={clip}
          duration={duration}
          time={shown}
          range={range}
          spriteUrl={spriteFor(clip)}
          onScrub={(t) => {
            setScrub(t);
            if (t != null) seek(t);
          }}
          onRange={setRange}
        />
        <div className="m-player__row">
          <button
            className="m-icon-btn m-icon-btn--solid"
            onClick={toggle}
            disabled={!src}
            aria-label={playing ? "Pause" : "Play"}
          >
            <Icon name={playing ? "pause" : "play"} />
          </button>
          <span className="m-player__time">
            {fmtTimecode(shown)} <span className="m-faint">/ {fmtTimecode(duration)}</span>
          </span>
          {choices.length > 1 && (
            <div className="m-seg" role="radiogroup" aria-label="Look">
              {choices.map((l) => (
                <button
                  key={l}
                  role="radio"
                  aria-checked={look === l}
                  className={look === l ? "is-on" : ""}
                  onClick={() => setLook(l)}
                >
                  {LOOK_LABEL[l]}
                </button>
              ))}
            </div>
          )}
        </div>
        <div className="m-player__row">
          <button
            className="m-btn m-btn--quiet"
            onClick={() =>
              setRange((r) => ({ t0: shown, t1: r.t1 != null && r.t1 > shown ? r.t1 : null }))
            }
          >
            Set in
          </button>
          <button
            className="m-btn m-btn--quiet"
            onClick={() =>
              setRange((r) => ({ t0: r.t0 != null && r.t0 < shown ? r.t0 : null, t1: shown }))
            }
          >
            Set out
          </button>
          {(range.t0 != null || range.t1 != null) && (
            <button className="m-btn m-btn--quiet" onClick={() => setRange({ t0: null, t1: null })}>
              Clear
            </button>
          )}
          <span className="m-grow" />
          <button className="m-btn m-btn--primary" onClick={() => setSheet(true)}>
            <Icon name="share" /> Export
          </button>
        </div>
        {(range.t0 != null || range.t1 != null) && (
          <p className="m-player__range">
            Range {fmtTimecode(t0)} – {fmtTimecode(t1)} ({fmtTimecode(Math.max(0, t1 - t0))})
          </p>
        )}
      </div>

      {sheet && (
        <ExportSheet
          clip={clip}
          range={range}
          look={isLog(clip.colorProfile) ? look : undefined}
          lookChoices={choices}
          onClose={() => setSheet(false)}
        />
      )}
    </div>
  );
}

interface ScrubProps {
  clip: LibraryClip;
  duration: number;
  time: number;
  range: Range;
  spriteUrl: string | null;
  onScrub: (t: number | null) => void;
  onRange: (r: Range) => void;
}

/** Scrub bar: drag anywhere to scrub (with a sprite preview above the finger), drag the
 * in/out handles to trim. */
function Scrubber({ clip, duration, time, range, spriteUrl, onScrub, onRange }: ScrubProps) {
  const track = useRef<HTMLDivElement>(null);
  const [drag, setDrag] = useState<"head" | "in" | "out" | null>(null);
  const [preview, setPreview] = useState<number | null>(null);
  const d = duration || 1;
  const pct = (t: number) => `${(Math.max(0, Math.min(d, t)) / d) * 100}%`;

  const at = (clientX: number) => {
    const r = track.current!.getBoundingClientRect();
    return Math.max(0, Math.min(1, (clientX - r.left) / r.width)) * d;
  };

  const move = (what: "head" | "in" | "out", x: number) => {
    const t = at(x);
    setPreview(t);
    if (what === "head") onScrub(t);
    else if (what === "in") {
      const v = Math.max(0, Math.min(t, (range.t1 ?? d) - 0.2));
      onRange({ ...range, t0: v });
      onScrub(v);
    } else {
      const v = Math.min(d, Math.max(t, (range.t0 ?? 0) + 0.2));
      onRange({ ...range, t1: v });
      onScrub(v);
    }
  };
  const start = (what: "head" | "in" | "out", e: React.PointerEvent) => {
    e.stopPropagation();
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
    setDrag(what);
    move(what, e.clientX);
  };
  const up = () => {
    setDrag(null);
    setPreview(null);
    onScrub(null);
  };

  const hasRange = range.t0 != null || range.t1 != null;
  return (
    <div className="m-scrub">
      {preview != null && clip.thumbs && (
        <div className="m-scrub__preview" style={{ left: pct(preview) }}>
          <Sprite url={spriteUrl} thumbs={clip.thumbs} index={tileAt(clip, preview)} />
          <span>{fmtTimecode(preview)}</span>
        </div>
      )}
      <div
        ref={track}
        className="m-scrub__track"
        onPointerDown={(e) => start("head", e)}
        onPointerMove={(e) => drag && move(drag, e.clientX)}
        onPointerUp={up}
        onPointerCancel={up}
        role="slider"
        aria-label="Position"
        aria-valuemin={0}
        aria-valuemax={Math.round(d)}
        aria-valuenow={Math.round(time)}
      >
        <div className="m-scrub__rail" />
        {hasRange && (
          <div
            className="m-scrub__range"
            style={{
              left: pct(range.t0 ?? 0),
              width: `calc(${pct(range.t1 ?? d)} - ${pct(range.t0 ?? 0)})`,
            }}
          />
        )}
        <div className="m-scrub__played" style={{ width: pct(time) }} />
        <div className="m-scrub__head" style={{ left: pct(time) }} />
        {hasRange && (
          <>
            <div
              className="m-scrub__handle m-scrub__handle--in"
              style={{ left: pct(range.t0 ?? 0) }}
              onPointerDown={(e) => start("in", e)}
              onPointerMove={(e) => drag && move(drag, e.clientX)}
              onPointerUp={up}
              onPointerCancel={up}
              aria-label="In point"
            />
            <div
              className="m-scrub__handle m-scrub__handle--out"
              style={{ left: pct(range.t1 ?? d) }}
              onPointerDown={(e) => start("out", e)}
              onPointerMove={(e) => drag && move(drag, e.clientX)}
              onPointerUp={up}
              onPointerCancel={up}
              aria-label="Out point"
            />
          </>
        )}
      </div>
    </div>
  );
}
