import { api, type JobEvent } from "../api";

// Media self-test (P1-T5 "done when"): a <video crossorigin="anonymous"> served by the
// service plays, seeks, and can be drawn into a WebGL texture without a SecurityError.

export interface SelftestResult {
  ok: boolean;
  played: boolean;
  seeked: boolean;
  seekTime: number | null;
  webgl: string;
  pixel: number[] | null;
  width: number;
  height: number;
  error: string | null;
}

function once(el: HTMLMediaElement, ev: string, timeoutMs: number): Promise<void> {
  return new Promise((resolve, reject) => {
    const t = setTimeout(() => reject(new Error(`timeout waiting for ${ev}`)), timeoutMs);
    el.addEventListener(
      ev,
      () => {
        clearTimeout(t);
        resolve();
      },
      { once: true },
    );
    el.addEventListener(
      "error",
      () => {
        clearTimeout(t);
        reject(new Error(`media error ${el.error?.code ?? "?"}`));
      },
      { once: true },
    );
  });
}

export async function runMediaSelftest(
  url: string,
  video: HTMLVideoElement,
): Promise<SelftestResult> {
  const r: SelftestResult = {
    ok: false,
    played: false,
    seeked: false,
    seekTime: null,
    webgl: "not run",
    pixel: null,
    width: 0,
    height: 0,
    error: null,
  };
  try {
    video.crossOrigin = "anonymous";
    video.muted = true;
    video.playsInline = true;
    video.src = url;
    await once(video, "loadeddata", 15000);
    r.width = video.videoWidth;
    r.height = video.videoHeight;
    await video.play();
    await new Promise((res) => setTimeout(res, 500));
    r.played = video.currentTime > 0;
    video.pause();
    const target = Math.min(1, (video.duration || 2) / 2);
    const seeked = once(video, "seeked", 10000);
    video.currentTime = target;
    await seeked;
    r.seeked = true;
    r.seekTime = video.currentTime;

    const canvas = document.createElement("canvas");
    canvas.width = 64;
    canvas.height = 64;
    const gl = canvas.getContext("webgl2");
    if (!gl) throw new Error("no WebGL2");
    const tex = gl.createTexture();
    gl.bindTexture(gl.TEXTURE_2D, tex);
    try {
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, video);
    } catch (e) {
      r.webgl = `blocked: ${String(e)}`;
      throw e;
    }
    const fb = gl.createFramebuffer();
    gl.bindFramebuffer(gl.FRAMEBUFFER, fb);
    gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, tex, 0);
    const px = new Uint8Array(4);
    gl.readPixels(
      Math.floor(video.videoWidth / 2),
      Math.floor(video.videoHeight / 2),
      1,
      1,
      gl.RGBA,
      gl.UNSIGNED_BYTE,
      px,
    );
    r.pixel = Array.from(px);
    r.webgl = "ok";
    r.ok = r.played && r.seeked;
  } catch (e) {
    r.error = String(e);
  }
  return r;
}

export interface DemoSelftestResult {
  ok: boolean;
  states: string[];
  progressEvents: number;
  error: string | null;
}

/** Start a demo job and watch its events arrive in the UI until it is done (with a retry). */
export async function runDemoSelftest(timeoutMs = 60000): Promise<DemoSelftestResult> {
  const r: DemoSelftestResult = { ok: false, states: [], progressEvents: 0, error: null };
  let unlisten: (() => void) | null = null;
  try {
    let clipId = -1;
    const seen: JobEvent[] = [];
    const done = new Promise<void>((resolve, reject) => {
      const t = setTimeout(() => reject(new Error("demo job did not finish")), timeoutMs);
      void api
        .onJobEvent((e) => {
          seen.push(e);
          if (e.clipId === clipId && (e.state === "done" || e.state === "failed")) {
            clearTimeout(t);
            resolve();
          }
        })
        .then((f) => (unlisten = f));
    });
    clipId = await api.addDemoJob();
    await done;
    const mine = seen.filter((e) => e.clipId === clipId);
    r.progressEvents = mine.filter((e) => e.state === "progress").length;
    r.states = mine.filter((e) => e.state !== "progress").map((e) => `${e.state}#${e.attempt}`);
    r.ok = r.progressEvents > 0 && r.states.includes("queued#1") && r.states.at(-1) === "done#2";
  } catch (e) {
    r.error = String(e);
  } finally {
    (unlisten as (() => void) | null)?.();
  }
  return r;
}
