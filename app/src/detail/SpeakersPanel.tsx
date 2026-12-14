// Speakers of a clip (P4-T3): one row per speaker track with its mic channel and how much
// it talks, plus the transcription summary. Naming speakers comes with People (Phase 6).
import type { ClipDetail } from "../api";

function channelName(ch: number | null): string | null {
  if (ch == null) return null;
  return ch === 0 ? "left mic" : "right mic";
}

export function SpeakersPanel({ detail }: { detail: ClipDetail }) {
  const t = detail.transcript;
  return (
    <section className="panel-section">
      <h3>Speakers</h3>
      {detail.speakers.length > 0 ? (
        <ul className="clip-detail__speakers">
          {detail.speakers.map((s) => (
            <li key={s.id}>
              <b>{s.person ?? s.label}</b>
              {[
                channelName(s.channel),
                s.speechS != null ? `${s.speechS.toFixed(1)} s` : null,
                `${s.lines} ${s.lines === 1 ? "line" : "lines"}`,
              ]
                .filter(Boolean)
                .map((x) => ` · ${x}`)
                .join("")}
            </li>
          ))}
        </ul>
      ) : (
        <p className="muted">{t ? "No speakers found." : "Not analysed yet."}</p>
      )}
      {t && (
        <p className="muted">
          {t.lines} {t.lines === 1 ? "line" : "lines"}, {t.words} words
          {t.language ? ` · ${t.language}` : ""} · {t.speechS.toFixed(1)} s of speech
          {t.dropped ? ` · ${t.dropped} dropped as likely hallucinations` : ""}
        </p>
      )}
    </section>
  );
}
