// The clip viewer (P3-T3): plays the proxy (or the camera LRF until the proxy exists)
// through the WebGL LUT renderer. Keys: L Log/Rec.709, V cycle look, Space play/pause,
// ←/→ one frame, Shift+←/→ one second, F false colour, Z zebra, D dither.
// What the picture shows (Log or Rec.709) is said three times: the Log | Rec.709 switch
// under the stage, the badge on the stage, and a short flash on the stage at each change.
import { useCallback, useEffect, useImperativeHandle, useRef, useState, type Ref } from "react";
import {
  mediaUrl,
  playUrl,
  type LibraryClip,
  type Look,
  type LooksView,
  type MediaAccess,
} from "../api";
import { fmtTimecode, isLog, PROFILE_LABEL } from "../format";
import { loadCube } from "./cube";
import { LutRenderer, type RenderOptions } from "./lutRenderer";
import "./Viewer.css";

export interface ViewerController {
  seek(t: number): void;
  play(): void;
  pause(): void;
  video(): HTMLVideoElement | null;
  renderer(): LutRenderer | null;
  setLutOn(on: boolean): void;
  setDither(on: boolean): void;
  /** Resolves once the LUT for the current look is on the GPU (or there is none). */
  lutReady(): Promise<void>;
}

interface Props {
  clip: LibraryClip;
  access: MediaAccess;
  looks: LooksView | null;
  startAt?: number;
  autoPlay?: boolean;
  /** Current playback time, ~4× a second. */
  onTime?: (t: number) => void;
  controller?: Ref<ViewerController | null>;
}

const LOOK_ORDER: Look[] = ["standard", "vivid", "off"];

function isTyping(e: KeyboardEvent): boolean {
  const t = e.target as HTMLElement | null;
  return !!t && (t.tagName === "INPUT" || t.tagName === "TEXTAREA" || t.tagName === "SELECT");
}

export function Viewer({ clip, access, looks, startAt, autoPlay, onTime, controller }: Props) {
  const videoRef = useRef<HTMLVideoElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const rendererRef = useRef<LutRenderer | null>(null);
  const lutPromise = useRef<Promise<void>>(Promise.resolve());
  const log = isLog(clip.colorProfile);
  const [lutOn, setLutOn] = useState(log && (looks?.viewerRec709 ?? true));
  const [look, setLook] = useState<Look>(looks?.selected[clip.colorProfile] ?? "standard");
  const [exposure, setExposure] = useState(0);
  const [scope, setScope] = useState<RenderOptions["scope"]>("none");
  const [dither, setDither] = useState(true);
  const [playing, setPlaying] = useState(false);
  const [time, setTime] = useState(0);
  const [duration, setDuration] = useState(clip.durationS ?? 0);
  const [error, setError] = useState<string | null>(null);
  const [loadedLut, setLoadedLut] = useState<string | null>(null);
  /** Counts picture-mode changes made here; each one flashes the new mode on the stage. */
  const [flash, setFlash] = useState(0);
  const opts = useRef<RenderOptions>({ lutOn, exposure, scope, dither });
  const fps = clip.proxyFps ?? clip.fps ?? 30;
  const src = playUrl(access, clip);
  const lutFile =
    log && look !== "off" ? (looks?.resolved[clip.colorProfile]?.[look] ?? null) : null;

  const redraw = useCallback(() => {
    const v = videoRef.current;
    const r = rendererRef.current;
    if (v && r) r.draw(v, opts.current);
  }, []);

  useEffect(() => {
    opts.current = { lutOn: lutOn && !!lutFile, exposure, scope, dither };
    redraw();
  }, [lutOn, lutFile, exposure, scope, dither, redraw]);

  // Renderer lifetime.
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    try {
      rendererRef.current = new LutRenderer(canvas);
    } catch (e) {
      queueMicrotask(() => setError(String(e)));
    }
    return () => {
      rendererRef.current?.dispose();
      rendererRef.current = null;
    };
  }, []);

  // LUT for the current look.
  useEffect(() => {
    if (!lutFile) {
      lutPromise.current = Promise.resolve();
      return;
    }
    let cancelled = false;
    lutPromise.current = loadCube(mediaUrl(access, "luts", lutFile))
      .then((cube) => {
        if (cancelled) return;
        rendererRef.current?.setLut(cube);
        setLoadedLut(lutFile);
        redraw();
      })
      .catch((e) => setError(`LUT: ${String(e)}`));
    return () => {
      cancelled = true;
    };
  }, [access, lutFile, redraw]);

  // Frame pump: draw every presented frame.
  useEffect(() => {
    const v = videoRef.current;
    if (!v) return;
    let handle = 0;
    let stopped = false;
    const onFrame = () => {
      if (stopped) return;
      redraw();
      handle = v.requestVideoFrameCallback(onFrame);
    };
    handle = v.requestVideoFrameCallback(onFrame);
    const onSeeked = () => redraw();
    v.addEventListener("seeked", onSeeked);
    v.addEventListener("loadeddata", onSeeked);
    return () => {
      stopped = true;
      v.cancelVideoFrameCallback(handle);
      v.removeEventListener("seeked", onSeeked);
      v.removeEventListener("loadeddata", onSeeked);
    };
  }, [redraw, src]);

  // Source and start position.
  useEffect(() => {
    const v = videoRef.current;
    if (!v || !src) return;
    setError(null);
    const onMeta = () => {
      setDuration(v.duration || clip.durationS || 0);
      if (startAt) v.currentTime = Math.min(startAt, Math.max(0, v.duration - 0.05));
      if (autoPlay) void v.play().catch(() => {});
    };
    v.addEventListener("loadedmetadata", onMeta, { once: true });
    v.src = src;
    return () => {
      v.removeEventListener("loadedmetadata", onMeta);
      // Release the hardware decoder now rather than at garbage collection: WebView2 has
      // no software HEVC decoder, so a leaked session can leave the next clip black.
      v.pause();
      v.removeAttribute("src");
      v.load();
    };
  }, [src, startAt, autoPlay, clip.durationS]);

  // Time display.
  useEffect(() => {
    const v = videoRef.current;
    if (!v) return;
    const tick = () => {
      setTime(v.currentTime);
      onTime?.(v.currentTime);
    };
    const id = window.setInterval(tick, 250);
    const onPlay = () => setPlaying(true);
    const onPause = () => {
      setPlaying(false);
      tick();
    };
    const onErr = () => setError(`playback error ${v.error?.code ?? ""}`);
    v.addEventListener("play", onPlay);
    v.addEventListener("pause", onPause);
    v.addEventListener("seeked", tick);
    v.addEventListener("error", onErr);
    return () => {
      window.clearInterval(id);
      v.removeEventListener("play", onPlay);
      v.removeEventListener("pause", onPause);
      v.removeEventListener("seeked", tick);
      v.removeEventListener("error", onErr);
    };
  }, [onTime]);

  const seek = useCallback((t: number) => {
    const v = videoRef.current;
    if (v) v.currentTime = Math.max(0, Math.min(t, (v.duration || t) - 0.001));
  }, []);

  const stepFrames = useCallback(
    (n: number) => {
      const v = videoRef.current;
      if (!v) return;
      v.pause();
      const cur = Math.floor(v.currentTime * fps + 1e-3);
      seek((cur + n + 0.5) / fps);
    },
    [fps, seek],
  );

  const togglePlay = useCallback(() => {
    const v = videoRef.current;
    if (!v) return;
    if (v.paused) void v.play().catch(() => {});
    else v.pause();
  }, []);

  const cycleLook = useCallback(() => {
    setLook((l) => LOOK_ORDER[(LOOK_ORDER.indexOf(l) + 1) % LOOK_ORDER.length] ?? "standard");
    setLutOn(true);
    setFlash((n) => n + 1);
  }, []);

  const showLut = useCallback((on: boolean | ((was: boolean) => boolean)) => {
    setLutOn(on);
    setFlash((n) => n + 1);
  }, []);

  useImperativeHandle(
    controller,
    () => ({
      seek,
      play: () => void videoRef.current?.play(),
      pause: () => videoRef.current?.pause(),
      video: () => videoRef.current,
      renderer: () => rendererRef.current,
      setLutOn,
      setDither,
      lutReady: () => lutPromise.current,
    }),
    [seek],
  );

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (isTyping(e) || e.ctrlKey || e.metaKey || e.altKey) return;
      switch (e.key) {
        case "l":
        case "L":
          if (log && lutFile) showLut((x) => !x);
          break;
        case "v":
        case "V":
          if (log) cycleLook();
          break;
        case " ":
          togglePlay();
          break;
        case "ArrowLeft":
          if (e.shiftKey) seek((videoRef.current?.currentTime ?? 0) - 1);
          else stepFrames(-1);
          break;
        case "ArrowRight":
          if (e.shiftKey) seek((videoRef.current?.currentTime ?? 0) + 1);
          else stepFrames(1);
          break;
        case "f":
        case "F":
          setScope((s) => (s === "falseColour" ? "none" : "falseColour"));
          break;
        case "z":
        case "Z":
          setScope((s) => (s === "zebra" ? "none" : "zebra"));
          break;
        case "d":
        case "D":
          setDither((d) => !d);
          break;
        default:
          return;
      }
      e.preventDefault();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [log, lutFile, showLut, cycleLook, togglePlay, seek, stepFrames]);

  const showingLut = log && lutOn && !!lutFile;
  const lutName = lutFile && loadedLut === lutFile ? lutFile : null;
  const portrait = (clip.proxyH ?? clip.height ?? 0) > (clip.proxyW ?? clip.width ?? 0);

  return (
    <div className="viewer">
      <div className={`viewer__stage${portrait ? " viewer__stage--portrait" : ""}`}>
        <video
          ref={videoRef}
          className="viewer__video"
          crossOrigin="anonymous"
          playsInline
          preload="auto"
        />
        <canvas ref={canvasRef} className="viewer__canvas" onClick={togglePlay} />
        {!src && !error && (
          <div className="viewer__message">
            <span className="viewer__message-title">No proxy yet</span>
            It is being made; the clip plays here as soon as it is ready.
          </div>
        )}
        {error && (
          <div className="viewer__message viewer__message--error" role="alert">
            {error}
          </div>
        )}
        <div className="viewer__badges">
          <span className={`badge badge--profile badge--${clip.colorProfile}`}>
            {PROFILE_LABEL[clip.colorProfile]}
          </span>
          {log &&
            (showingLut ? (
              <span className="badge">Rec.709 · {look}</span>
            ) : (
              <span className="badge badge--warn">Log · no LUT</span>
            ))}
          {clip.playable === "lrf" && <span className="badge badge--warn">LRF preview</span>}
          {scope !== "none" && (
            <span className="badge">{scope === "zebra" ? "Zebra" : "False colour"}</span>
          )}
        </div>
        {log && flash > 0 && (
          <div key={flash} className="viewer__flash" aria-hidden="true">
            {showingLut ? `Rec.709 · ${look}` : "Log"}
          </div>
        )}
      </div>
      <div className="viewer__controls">
        <button
          className="viewer__play"
          onClick={togglePlay}
          aria-label={playing ? "Pause" : "Play"}
          title="Play / pause (Space)"
          disabled={!src}
        >
          {playing ? "Pause" : "Play"}
        </button>
        <input
          className="viewer__scrub"
          type="range"
          min={0}
          max={duration || 0}
          step={1 / fps}
          value={Math.min(time, duration || 0)}
          onChange={(e) => {
            const t = Number(e.target.value);
            setTime(t);
            seek(t);
          }}
          aria-label="Position"
        />
        <span className="viewer__time">
          {fmtTimecode(time)} <span className="viewer__time-total">/ {fmtTimecode(duration)}</span>
        </span>
      </div>
      <div className="viewer__controls viewer__controls--secondary">
        {log ? (
          <>
            <div
              className="viewer__mode"
              role="group"
              aria-label="Picture"
              title={
                lutFile
                  ? "Show the camera's Log picture or the Rec.709 look (L)"
                  : look === "off"
                    ? "The look is off: press V to pick one"
                    : "No LUT file for this look in luts/"
              }
            >
              <button aria-pressed={!showingLut} onClick={() => showLut(false)}>
                Log
              </button>
              <button aria-pressed={showingLut} disabled={!lutFile} onClick={() => showLut(true)}>
                Rec.709
              </button>
              <kbd>L</kbd>
            </div>
            <button className="viewer__look" onClick={cycleLook} title="Cycle look (V)">
              <span className="viewer__label">Look</span> {look}
            </button>
          </>
        ) : (
          <span
            className="viewer__mode-fixed"
            title="No LUT for this profile (HLG is tone-mapped in the proxy)"
          >
            {PROFILE_LABEL[clip.colorProfile]} · shown as is
          </span>
        )}
        <span className="viewer__sep" />
        <label className="viewer__exposure" title="Double-click the slider to reset">
          <span className="viewer__label">Exposure</span>
          <span className="viewer__exposure-value">
            {exposure > 0 ? "+" : ""}
            {exposure.toFixed(1)}
          </span>
          <input
            type="range"
            min={-3}
            max={3}
            step={0.1}
            value={exposure}
            onChange={(e) => setExposure(Number(e.target.value))}
            onDoubleClick={() => setExposure(0)}
          />
        </label>
        <span className="viewer__sep" />
        <button
          aria-pressed={scope === "falseColour"}
          onClick={() => setScope((s) => (s === "falseColour" ? "none" : "falseColour"))}
          title="False colour (F)"
        >
          False colour
        </button>
        <button
          aria-pressed={scope === "zebra"}
          onClick={() => setScope((s) => (s === "zebra" ? "none" : "zebra"))}
          title="Zebra above 95% (Z)"
        >
          Zebra
        </button>
        <button aria-pressed={dither} onClick={() => setDither((d) => !d)} title="Dither (D)">
          Dither
        </button>
        {lutName && (
          <span className="viewer__lut muted" title={lutName}>
            {lutName}
          </span>
        )}
      </div>
    </div>
  );
}
