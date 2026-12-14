// Viewer self-test (P3-T1/T3/T4 "done when"), run inside the real webview when the app is
// started with DAILIES_SELFTEST_VIEWER=1 on a library with proxies:
//  - seek accuracy: after seeking to frame k, the frame shown is identified by comparing it
//    with ffmpeg renders of frames k-1, k and k+1 (pixels, not timestamps);
//  - colour, for one D-Log and one D-Log2 clip, mean/max CIEDE2000 (dither off):
//      "off":      browser frame without LUT vs ffmpeg tv->pc of the same proxy frame
//                  (the webview's decode + YUV->RGB path, 8-bit, P0-T5);
//      "shader":   browser frame with LUT vs ffmpeg lut3d (tetrahedral) applied to the
//                  browser's own 8-bit frame (the shader alone: the P3-T3 criterion);
//      "<look>":   browser frame with LUT vs the full-precision ffmpeg reference (end to end);
//  - LUT toggling while playing: dropped frames;
//  - grid: 10k synthetic clips scrolled programmatically, frame times.
// Results go to <library>/logs/selftest-viewer.json via `report_selftest`.
import { useEffect, useMemo, useRef, useState } from "react";
import { api, mediaUrl, spriteUrl, type LibraryClip } from "../api";
import { frameTime } from "../format";
import { LibraryGrid } from "../library/LibraryGrid";
import { MediaContext, useMedia } from "../media";
import { syntheticClips } from "../mock";
import { Viewer, type ViewerController } from "../viewer/Viewer";
import { compareRgba, type DeltaStats } from "./deltaE";
import "./ViewerSelftest.css";

interface Props {
  clips: LibraryClip[];
  onDone: () => void;
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

async function until(f: () => boolean, ms = 20000): Promise<void> {
  const t0 = performance.now();
  while (!f()) {
    if (performance.now() - t0 > ms) throw new Error("timeout");
    await sleep(30);
  }
}

function withTimeout<T>(p: Promise<T>, ms: number, what: string): Promise<T> {
  return Promise.race([
    p,
    sleep(ms).then(() => {
      throw new Error(`timeout: ${what}`);
    }),
  ]);
}

async function seekTo(v: HTMLVideoElement, t: number): Promise<void> {
  const seeked = new Promise<void>((r) => v.addEventListener("seeked", () => r(), { once: true }));
  v.currentTime = t;
  await withTimeout(seeked, 10000, `seek to ${t.toFixed(3)}`);
  await sleep(150);
}

/** 32×18 average-pooled RGB of an RGBA frame (diagnostics: find the shown frame offline). */
function downsample(px: Uint8Array, w: number, h: number): number[] {
  const out: number[] = [];
  const bw = Math.floor(w / 32);
  const bh = Math.floor(h / 18);
  for (let by = 0; by < 18; by++) {
    for (let bx = 0; bx < 32; bx++) {
      const sum = [0, 0, 0];
      for (let y = by * bh; y < (by + 1) * bh; y += 4) {
        for (let x = bx * bw; x < (bx + 1) * bw; x += 4) {
          const i = (y * w + x) * 4;
          sum[0]! += px[i]!;
          sum[1]! += px[i + 1]!;
          sum[2]! += px[i + 2]!;
        }
      }
      const n = Math.ceil(bh / 4) * Math.ceil(bw / 4);
      out.push(...sum.map((v) => Math.round(v / n)));
    }
  }
  return out;
}

/** RGBA -> base64 rgb24 (for handing the browser's frame to ffmpeg). */
function rgbaToBase64Rgb(px: Uint8Array): string {
  const rgb = new Uint8Array((px.length / 4) * 3);
  for (let i = 0, j = 0; i < px.length; i += 4, j += 3) {
    rgb[j] = px[i]!;
    rgb[j + 1] = px[i + 1]!;
    rgb[j + 2] = px[i + 2]!;
  }
  let bin = "";
  for (let i = 0; i < rgb.length; i += 0x8000) {
    bin += String.fromCharCode(...rgb.subarray(i, i + 0x8000));
  }
  return btoa(bin);
}

/** Raw rgb24 reference from the service, as RGBA. */
async function loadRaw(url: string, w: number, h: number): Promise<Uint8Array> {
  const buf = new Uint8Array(await (await fetch(url)).arrayBuffer());
  if (buf.length !== w * h * 3)
    throw new Error(`reference is ${buf.length} bytes, expected ${w * h * 3}`);
  const out = new Uint8Array(w * h * 4);
  for (let i = 0, j = 0; i < buf.length; i += 3, j += 4) {
    out[j] = buf[i]!;
    out[j + 1] = buf[i + 1]!;
    out[j + 2] = buf[i + 2]!;
    out[j + 3] = 255;
  }
  return out;
}

interface ColourResult extends DeltaStats {
  clip: string;
  profile: string;
  frame: number;
  presented: number;
  lut: string;
}

export default function ViewerSelftest({ clips, onDone }: Props) {
  const { access, looks, spriteFor } = useMedia();
  const [clip, setClip] = useState<LibraryClip | null>(null);
  const [grid, setGrid] = useState(false);
  const [status, setStatus] = useState("starting");
  const ctl = useRef<ViewerController | null>(null);
  const gridRef = useRef<HTMLDivElement | null>(null);
  const started = useRef(false);

  // 10k synthetic clips that borrow the real clips' sprites (so tiles carry real images).
  const synthetic = useMemo(() => {
    const real = clips.filter((c) => c.thumbs);
    return syntheticClips(10_000).map((c, i) => {
      const r = real[i % Math.max(1, real.length)];
      return r
        ? {
            ...c,
            thumbs: r.thumbs,
            colorProfile: r.colorProfile,
            width: r.width,
            height: r.height,
            realId: r.id,
          }
        : c;
    });
  }, [clips]);
  const gridMedia = useMemo(
    () => ({
      access,
      looks,
      spriteFor: (c: LibraryClip) => {
        const realId = (c as LibraryClip & { realId?: number }).realId;
        const r = realId != null ? clips.find((x) => x.id === realId) : undefined;
        return r && access ? spriteUrl(access, r) : spriteFor(c);
      },
    }),
    [access, looks, clips, spriteFor],
  );

  useEffect(() => {
    if (started.current || !access || !looks) return;
    started.current = true;
    void (async () => {
      const result: Record<string, unknown> = { at: new Date().toISOString() };
      const errors: string[] = [];
      const seeks: {
        clip: string;
        frame: number;
        presented: number;
        matchErr: number;
        currentTime: number;
        tiny: number[];
      }[] = [];
      const colour: ColourResult[] = [];
      try {
        for (const profile of ["dlog", "dlog2"] as const) {
          const c = clips.find((x) => x.colorProfile === profile && x.playable === "proxy");
          if (!c) {
            errors.push(`no ${profile} clip with a proxy`);
            continue;
          }
          setStatus(`viewer: ${c.originalName}`);
          // Unmount the previous viewer first, or the controller still points at its video.
          setClip(null);
          await until(() => ctl.current === null);
          void api.reportSelftest(
            { step: `start ${profile} ${c.originalName}` },
            "viewer-progress",
          );
          setClip(c);
          await until(() => (ctl.current?.video()?.readyState ?? 0) >= 2);
          await withTimeout(ctl.current!.lutReady(), 20000, "LUT load");
          void api.reportSelftest(
            { step: `ready ${profile}`, rs: ctl.current!.video()!.readyState },
            "viewer-progress",
          );
          ctl.current!.setDither(false);
          ctl.current!.setLutOn(true);
          const v = ctl.current!.video()!;
          v.pause();
          const fps = c.proxyFps ?? c.fps ?? 30;
          const frames = Math.floor((c.durationS ?? 1) * fps);
          const look = looks.selected[profile] ?? "standard";
          const r = ctl.current!.renderer()!;
          const ref = async (frame: number, lk: string) => {
            const name = await api.selftestReference(c.id, frame, lk);
            return loadRaw(mediaUrl(access, "thumbs", name), r.canvas.width, r.canvas.height);
          };
          for (const k of [12, Math.floor(frames / 2), frames - 10]) {
            await seekTo(v, frameTime(k, fps));
            r.draw(v, { lutOn: false, exposure: 0, scope: "none", dither: false });
            const pxOff = r.readPixels();
            const { width: w, height: h } = r.canvas;
            // Which frame is on screen: the closest of k-1, k, k+1.
            let best = k;
            let bestRef: Uint8Array | null = null;
            let bestErr = Infinity;
            for (const cand of [k - 1, k, k + 1]) {
              const rr = await ref(cand, "off");
              const e = compareRgba(pxOff, rr, w, h, 8).meanAbs8bit;
              if (e < bestErr) {
                bestErr = e;
                best = cand;
                bestRef = rr;
              }
            }
            seeks.push({
              clip: c.originalName,
              frame: k,
              presented: best,
              matchErr: bestErr,
              currentTime: v.currentTime,
              tiny: downsample(pxOff, w, h),
            });
            colour.push({
              clip: c.originalName,
              profile,
              frame: k,
              presented: best,
              lut: "off",
              ...compareRgba(pxOff, bestRef!, w, h, 2),
            });
            r.draw(v, { lutOn: true, exposure: 0, scope: "none", dither: false });
            const pxOn = r.readPixels();
            colour.push({
              clip: c.originalName,
              profile,
              frame: k,
              presented: best,
              lut: look,
              ...compareRgba(pxOn, await ref(best, look), w, h, 2),
            });
            const shaderRef = await api.selftestApplyLut(c.id, look, w, h, rgbaToBase64Rgb(pxOff));
            colour.push({
              clip: c.originalName,
              profile,
              frame: k,
              presented: best,
              lut: "shader",
              ...compareRgba(
                pxOn,
                await loadRaw(mediaUrl(access, "thumbs", shaderRef, `${k}-${Date.now()}`), w, h),
                w,
                h,
                2,
              ),
            });
          }
          // LUT toggling while playing: count presented and dropped frames.
          await seekTo(v, 0);
          const q0 = v.getVideoPlaybackQuality();
          let presentedFrames = 0;
          let playing = true;
          const count = () => {
            presentedFrames++;
            if (playing) v.requestVideoFrameCallback(count);
          };
          v.requestVideoFrameCallback(count);
          v.muted = true;
          await withTimeout(v.play(), 10000, "play");
          const t0 = performance.now();
          let on = true;
          while (performance.now() - t0 < 3000) {
            on = !on;
            ctl.current!.setLutOn(on);
            await sleep(200);
          }
          v.pause();
          playing = false;
          const q1 = v.getVideoPlaybackQuality();
          const secs = (performance.now() - t0) / 1000;
          result[`toggle_${profile}`] = {
            seconds: secs,
            expectedFrames: Math.round(secs * fps),
            presentedFrames,
            dropped: q1.droppedVideoFrames - q0.droppedVideoFrames,
          };
        }
        setClip(null);
        // Display refresh (a Remote Desktop session runs at ~30 Hz, which caps everything).
        const ivs: number[] = [];
        await new Promise<void>((resolve) => {
          let last = 0;
          const tick = (now: number) => {
            if (last) ivs.push(now - last);
            last = now;
            if (ivs.length < 60) requestAnimationFrame(tick);
            else resolve();
          };
          requestAnimationFrame(tick);
        });
        ivs.sort((a, b) => a - b);
        result.displayHz = 1000 / (ivs[30] ?? 16.7);
        // Grid with 10k synthetic clips.
        setStatus("grid: 10k clips");
        setGrid(true);
        await until(() => !!gridRef.current && gridRef.current.scrollHeight > 10_000);
        await sleep(800);
        const el = gridRef.current!;
        const dts: number[] = [];
        await new Promise<void>((resolve) => {
          let last = performance.now();
          const t0 = last;
          const tick = (now: number) => {
            dts.push(now - last);
            last = now;
            el.scrollTop += 40;
            if (now - t0 < 5000) requestAnimationFrame(tick);
            else resolve();
          };
          requestAnimationFrame(tick);
        });
        dts.shift();
        const sorted = [...dts].sort((a, b) => a - b);
        result.grid = {
          clips: synthetic.length,
          frames: dts.length,
          fps: dts.length / (dts.reduce((s, d) => s + d, 0) / 1000),
          p50ms: sorted[Math.floor(sorted.length * 0.5)],
          p95ms: sorted[Math.floor(sorted.length * 0.95)],
          maxMs: sorted[sorted.length - 1],
          over25ms: dts.filter((d) => d > 25).length,
          domTiles: el.querySelectorAll(".clip-tile").length,
          scrolledPx: el.scrollTop,
        };
        setGrid(false);
      } catch (e) {
        errors.push(String(e));
      }
      const maxSeekErr = Math.max(0, ...seeks.map((s) => Math.abs(s.presented - s.frame)));
      // The P3-T3 criterion is about the shader: compare on identical (8-bit) input.
      const shader = colour.filter((c) => c.lut === "shader");
      const worst = shader.reduce((m, c) => Math.max(m, c.max), 0);
      const meanWorst = shader.reduce((m, c) => Math.max(m, c.mean), 0);
      const e2e = colour.filter((c) => c.lut !== "off" && c.lut !== "shader");
      result.seeks = seeks;
      result.colour = colour;
      result.errors = errors;
      result.endToEnd = {
        worstMean: e2e.reduce((m, c) => Math.max(m, c.mean), 0),
        worstMax: e2e.reduce((m, c) => Math.max(m, c.max), 0),
      };
      result.summary = {
        maxSeekErrorFrames: maxSeekErr,
        worstMeanDeltaE: meanWorst,
        worstMaxDeltaE: worst,
      };
      result.ok =
        errors.length === 0 && shader.length > 0 && maxSeekErr <= 1 && meanWorst < 1 && worst < 3;
      setStatus("done");
      await api.reportSelftest(result, "viewer");
      onDone();
    })();
  }, [access, looks, clips, synthetic, onDone]);

  return (
    <div className="viewer-selftest">
      <div className="viewer-selftest__status">Viewer self-test: {status}</div>
      {clip && access && (
        <div className="viewer-selftest__viewer">
          <Viewer key={clip.id} clip={clip} access={access} looks={looks} controller={ctl} />
        </div>
      )}
      {grid && (
        <MediaContext.Provider value={gridMedia}>
          <div className="viewer-selftest__grid">
            <LibraryGrid
              clips={synthetic}
              selectedId={null}
              onSelect={() => {}}
              onOpen={() => {}}
              scrollRef={gridRef}
            />
          </div>
        </MediaContext.Provider>
      )}
    </div>
  );
}
