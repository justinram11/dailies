// Clip metadata: the useful fields up front, the full raw dump (ExifTool, ffprobe, djmd,
// time decision) collapsed below.
import type { ClipDetail } from "../api";
import { fmtBytes, fmtDuration, fmtTimeOfDay } from "../format";

function Field({ k, v }: { k: string; v: React.ReactNode }) {
  if (v == null || v === "") return null;
  return (
    <>
      <dt>{k}</dt>
      <dd>{v}</dd>
    </>
  );
}

const SETUPS: Record<string, string> = {
  none: "No audio",
  builtin: "Built-in mic",
  one_mic: "One DJI Mic",
  two_mics: "Two DJI Mics (one per channel)",
  unknown: "Not analysed yet",
};

/** The mic setup the audio stage detected (P4-T1) and what it kept. */
function audioText(detail: ClipDetail): string {
  const a = detail.audio;
  const setup = SETUPS[a?.setup ?? detail.extra.audioSetup] ?? detail.extra.audioSetup;
  if (!a || a.setup === "none") return setup;
  const kept =
    a.kept === "both"
      ? "both channels kept"
      : a.kept === "mix"
        ? "downmixed"
        : `${a.kept} channel kept`;
  const slow = a.source === "aac" ? ` · real-time AAC, ×${a.timeScale} onto the video` : "";
  return `${setup} · ${kept}${slow}`;
}

export function MetadataPanel({ detail }: { detail: ClipDetail }) {
  const c = detail.clip;
  const p = detail.proxy;
  const tz =
    c.tzOffsetMin != null
      ? `UTC${c.tzOffsetMin >= 0 ? "+" : "−"}${Math.floor(Math.abs(c.tzOffsetMin) / 60)}:${String(Math.abs(c.tzOffsetMin) % 60).padStart(2, "0")}`
      : null;
  return (
    <section className="panel-section">
      <h3>Metadata</h3>
      <dl className="meta-list">
        <Field k="Date" v={c.localDate} />
        <Field k="Time" v={`${fmtTimeOfDay(c.startUtc, c.tzOffsetMin)}${tz ? ` (${tz})` : ""}`} />
        <Field k="Clock" v={`${c.timeSource}${c.timeFlag ? ` · ${c.timeFlag}` : ""}`} />
        <Field k="Duration" v={fmtDuration(c.durationS)} />
        <Field k="Resolution" v={c.width && c.height ? `${c.width}×${c.height}` : null} />
        <Field
          k="Frame rate"
          v={
            c.fps
              ? `${c.fps.toFixed(3)}${c.captureFps && c.slowmoFactor && c.slowmoFactor > 1 ? ` (captured at ${c.captureFps.toFixed(2)}, ${c.slowmoFactor}× slow motion)` : ""}`
              : null
          }
        />
        <Field
          k="Codec"
          v={detail.extra.codec ? `${detail.extra.codec} ${detail.extra.bitDepth ?? ""}-bit` : null}
        />
        <Field k="ISO" v={c.iso} />
        <Field k="Shutter" v={c.shutter} />
        <Field k="White balance" v={c.wb ? `${c.wb} K` : null} />
        <Field k="Lens" v={detail.extra.lens} />
        <Field k="Audio" v={audioText(detail)} />
        <Field k="Camera" v={`${c.cameraModel ?? ""} ${detail.extra.serial ?? ""}`.trim()} />
        <Field k="Camera tag" v={c.colorProfileRaw} />
        <Field k="Files" v={`${c.files} · ${fmtBytes(c.bytes)}`} />
        <Field
          k="Proxy"
          v={
            p
              ? `${p.codec.toUpperCase()} ${p.width}×${p.height}${p.tonemapped ? ", HLG tone-mapped" : ""}${p.hasAudio ? "" : ", no audio"} · ${p.encoder}${p.encodeS ? ` ${p.encodeS.toFixed(1)} s` : ""}`
              : "not made yet"
          }
        />
      </dl>
      <details className="meta-raw">
        <summary>Raw metadata</summary>
        <pre>{JSON.stringify(detail.raw, null, 2)}</pre>
      </details>
    </section>
  );
}
