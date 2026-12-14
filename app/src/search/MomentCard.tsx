// One search result (P7-T3): the thumbnail at the hit time, the snippet with the matched
// words marked, why it matched (said / seen / in the caption: M4 hybrid search), the scene
// caption for visual matches, and where/when it is.
import { useContext, type MouseEvent, type ReactNode } from "react";
import type { LibraryClip, Moment } from "../api";
import { fmtDateShort, fmtTimeOfDay, PROFILE_LABEL } from "../format";
import { Sprite } from "../library/Sprite";
import { MediaContext } from "../media";
import { clickIntent, type Mods } from "../selection";
import { focusSnippet, shortTimecode, tileAt } from "./searchLogic";
import "./MomentCard.css";

interface Props {
  id: string;
  moment: Moment;
  /** The clip as the library grid has it (thumbnails); null while unknown. */
  clip: LibraryClip | null;
  active: boolean;
  /** Say why it was found ("Said", "Seen", "In caption"). */
  showSources: boolean;
  /** Tag an any-word match on the card (when no divider groups them). */
  showPartial: boolean;
  /** Its clip is in the multi-select (every moment of a clip shows it). */
  picked: boolean;
  /** Something is selected: a plain click toggles instead of opening. */
  selecting: boolean;
  onPick: (mods: Mods) => void;
  onOpen: () => void;
  onHover: (e: MouseEvent) => void;
}

const SIGNAL_LABEL: Record<string, string> = {
  said: "Said",
  seen: "Seen",
  caption: "In caption",
};
const SIGNAL_HINT: Record<string, string> = {
  said: "Matches what was said (the words, or what the speech is about)",
  seen: "Matches what the scene shows (the picture or its description)",
  caption: "The scene description contains these words",
};
/** 12 px glyphs for the "why" tags: a speech bubble, an eye, lines of text. */
const SIGNAL_ICON: Record<string, ReactNode> = {
  said: (
    <path d="M2 2.5h8a1 1 0 0 1 1 1v3.5a1 1 0 0 1-1 1H6.5L4 10V8H2a1 1 0 0 1-1-1V3.5a1 1 0 0 1 1-1z" />
  ),
  seen: (
    <>
      <path d="M1 6s1.8-3.25 5-3.25S11 6 11 6 9.2 9.25 6 9.25 1 6 1 6z" />
      <circle cx="6" cy="6" r="1.4" />
    </>
  ),
  caption: <path d="M1.5 3.25h9M1.5 6h9M1.5 8.75h5.5" />,
};
function SignalIcon({ signal }: { signal: string }) {
  const icon = SIGNAL_ICON[signal];
  if (!icon) return null;
  return (
    <svg
      className="moment-card__why-icon"
      viewBox="0 0 12 12"
      width="12"
      height="12"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      {icon}
    </svg>
  );
}

export function MomentCard({
  id,
  moment: m,
  clip,
  active,
  showSources,
  showPartial,
  picked,
  selecting,
  onPick,
  onOpen,
  onHover,
}: Props) {
  const media = useContext(MediaContext);
  const thumbs = clip?.thumbs ?? null;
  const index = thumbs ? tileAt(thumbs, (m.t0 + m.t1) / 2) : undefined;
  const wholeClip = m.sources.includes("clip");
  const said = focusSnippet(m.snippet);
  const caption = focusSnippet(m.caption ?? []);
  // The main text: what was said, else what is seen; the caption under it when both.
  const snippet = said.length ? said : caption;
  const captionBelow = said.length > 0 && caption.length > 0;
  // The main text is a description of the picture, not something anyone said.
  const seenText = said.length === 0 && caption.length > 0;
  const signals = m.signals ?? [];
  const slowmo = m.clip.slowmoFactor && m.clip.slowmoFactor > 1 ? m.clip.slowmoFactor : null;
  const when = [
    m.clip.localDate ? fmtDateShort(m.clip.localDate) : null,
    fmtTimeOfDay(m.atUtc ?? m.clip.startUtc, m.clip.tzOffsetMin),
  ]
    .filter(Boolean)
    .join(" · ");
  return (
    <li
      id={id}
      role="option"
      aria-selected={active}
      aria-checked={picked}
      className={`moment-card${active ? " moment-card--active" : ""}${picked ? " moment-card--picked" : ""}${selecting ? " moment-card--selecting" : ""}`}
      onMouseDown={(e) => e.preventDefault() /* keep focus in the search field */}
      onClick={(e) => {
        const intent = clickIntent(selecting, e);
        if (intent === "open") onOpen();
        else onPick({ shift: intent === "range" });
      }}
      onMouseMove={onHover}
    >
      <input
        type="checkbox"
        className="media-check moment-card__check"
        tabIndex={-1}
        aria-label={`Select ${m.clip.originalName}`}
        checked={picked}
        onChange={() => {}}
        onMouseDown={(e) => e.preventDefault()}
        onClick={(e) => {
          e.stopPropagation();
          onPick({ shift: e.shiftKey });
        }}
      />
      <div className="moment-card__thumb">
        <Sprite url={clip ? (media.spriteFor(clip) ?? null) : null} thumbs={thumbs} index={index} />
        <span className="badge moment-card__tc tabular">
          {wholeClip ? shortTimecode(m.clip.durationS ?? 0) : shortTimecode(m.t0)}
        </span>
      </div>
      <div className="moment-card__body">
        <p
          className={`moment-card__snippet${snippet.length ? "" : " moment-card__snippet--none"}${seenText ? " moment-card__snippet--seen" : ""}`}
        >
          {snippet.length
            ? snippet.map((p, i) =>
                p.hit ? <mark key={i}>{p.text}</mark> : <span key={i}>{p.text}</span>,
              )
            : wholeClip
              ? "Whole clip"
              : "No text at this moment"}
        </p>
        {captionBelow && (
          <p className="moment-card__caption" title="What the scene shows">
            <SignalIcon signal="seen" />
            {caption.map((p, i) =>
              p.hit ? <mark key={i}>{p.text}</mark> : <span key={i}>{p.text}</span>,
            )}
          </p>
        )}
        <div className="moment-card__meta">
          {m.speakers.length > 0 && (
            <span className="moment-card__who">{m.speakers.join(", ")}</span>
          )}
          <span className="moment-card__when tabular">{when}</span>
          <span className="moment-card__name" title={m.clip.originalName}>
            {m.clip.originalName}
          </span>
        </div>
        <div className="moment-card__tags">
          {showSources &&
            signals.map((x) => (
              <span
                key={x}
                className="moment-card__tag moment-card__tag--why"
                title={SIGNAL_HINT[x]}
              >
                <SignalIcon signal={x} />
                {SIGNAL_LABEL[x] ?? x}
              </span>
            ))}
          <span className="moment-card__tag">
            <span className={`moment-card__dot moment-card__dot--${m.clip.colorProfile}`} />
            {PROFILE_LABEL[m.clip.colorProfile] ?? m.clip.colorProfile}
          </span>
          {slowmo && <span className="moment-card__tag">Slow-mo {slowmo}×</span>}
          {showSources && m.sources.includes("person") && (
            <span className="moment-card__tag">Person</span>
          )}
          {showPartial && m.partial && <span className="moment-card__tag">Some words</span>}
          {m.lowConf && (
            <span
              className="moment-card__tag moment-card__tag--warn"
              title="The transcriber was unsure of this line"
            >
              Unsure transcript
            </span>
          )}
        </div>
      </div>
    </li>
  );
}
