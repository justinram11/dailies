// A grid tile (P3-T4): poster, duration, profile badge, people, backup state. Moving the
// mouse across the tile scrubs the filmstrip (P3-T2). Multi-select: a checkbox in the corner
// (shown on hover, on the current tile and while anything is selected); Ctrl/Cmd-click
// toggles, Shift-click selects a range, and once something is selected a plain click toggles
// too (clickIntent in selection.ts).
import { memo, useState } from "react";
import type { LibraryClip } from "../api";
import { fmtDuration, fmtTimeOfDay, PROFILE_LABEL } from "../format";
import { clickIntent, type Mods } from "../selection";
import { Sprite } from "./Sprite";
import "./ClipTile.css";

interface Props {
  clip: LibraryClip;
  spriteUrl: string | null;
  /** The current tile (where the keyboard acts). */
  selected: boolean;
  /** In the multi-select. */
  picked: boolean;
  /** Something is selected: a plain click toggles instead of only making it current. */
  selecting: boolean;
  onSelect: (clip: LibraryClip) => void;
  onOpen: (clip: LibraryClip, t?: number) => void;
  onPick: (clip: LibraryClip, mods: Mods) => void;
}

/** Only the exceptions get words in the tile; "backed up" is a quiet dot. */
const BACKUP_SHORT: Partial<Record<LibraryClip["backup"], string>> = {
  partial: "Partly backed up",
  pending: "Not backed up",
};

const BACKUP_LABEL: Record<LibraryClip["backup"], string> = {
  backed_up: "Backed up",
  partial: "Partly backed up",
  pending: "Not backed up yet",
  off: "Backup not set up",
};

/** P9-T4: the original lives in the backup only. */
function CloudIcon() {
  return (
    <svg width="14" height="10" viewBox="0 0 14 10" aria-hidden="true">
      <path
        d="M4 9.5h6.5a3 3 0 0 0 .4-5.97A4 4 0 0 0 3.3 4.6 2.5 2.5 0 0 0 4 9.5z"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function initials(name: string | null, id: number): string {
  if (!name) return `#${id}`;
  return name
    .split(/\s+/)
    .map((w) => w[0] ?? "")
    .join("")
    .slice(0, 2)
    .toUpperCase();
}

export const ClipTile = memo(function ClipTile({
  clip,
  spriteUrl,
  selected,
  picked,
  selecting,
  onSelect,
  onOpen,
  onPick,
}: Props) {
  const [scrub, setScrub] = useState<number | null>(null);
  const t = clip.thumbs;
  const scrubTime = scrub != null && t ? ((t.frames[scrub] ?? 0) + 0.5) / t.fps : undefined;
  return (
    <div
      className={`clip-tile${selected ? " clip-tile--selected" : ""}${picked ? " clip-tile--picked" : ""}`}
      id={`clip-${clip.id}`}
      role="option"
      aria-selected={picked}
      title={clip.originalName}
      onClick={(e) => {
        onSelect(clip);
        const intent = clickIntent(selecting, e);
        if (intent !== "open") onPick(clip, { shift: intent === "range" });
      }}
      onDoubleClick={() => onOpen(clip, scrubTime)}
      onMouseMove={(e) => {
        if (!t) return;
        const r = e.currentTarget.getBoundingClientRect();
        const f = (e.clientX - r.left) / r.width;
        setScrub(Math.max(0, Math.min(t.count - 1, Math.floor(f * t.count))));
      }}
      onMouseLeave={() => setScrub(null)}
    >
      <div className="clip-tile__media">
        <input
          type="checkbox"
          className="media-check clip-tile__check"
          tabIndex={-1}
          aria-label={`Select ${clip.originalName}`}
          checked={picked}
          onChange={() => {}}
          onClick={(e) => {
            // The checkbox always toggles (Shift: a range), whatever is selected.
            e.stopPropagation();
            onSelect(clip);
            onPick(clip, { shift: e.shiftKey });
          }}
          onDoubleClick={(e) => e.stopPropagation()}
        />
        <Sprite url={spriteUrl} thumbs={t} index={scrub ?? undefined} />
        {scrub != null && t && (
          <div className="clip-tile__scrubbar">
            <div
              className="clip-tile__scrubpos"
              style={{ width: `${((scrub + 1) / t.count) * 100}%` }}
            />
          </div>
        )}
        <div className="clip-tile__badges">
          <span className={`badge badge--profile badge--${clip.colorProfile}`}>
            {PROFILE_LABEL[clip.colorProfile]}
          </span>
          {clip.slowmoFactor && clip.slowmoFactor > 1 && (
            <span className="badge" title={`Slow motion, ${clip.slowmoFactor}×`}>
              {clip.slowmoFactor}× slow
            </span>
          )}
          {clip.playable === "none" && <span className="badge badge--quiet">no proxy yet</span>}
          {clip.originalState === "evicted" && (
            <span
              className="badge badge--cloud"
              title="Original in the backup only (removed here to free space); the proxy plays as usual"
              role="img"
              aria-label="Original in the backup only"
            >
              <CloudIcon />
            </span>
          )}
        </div>
        <span className="clip-tile__duration badge">{fmtDuration(clip.durationS)}</span>
      </div>
      <div className="clip-tile__meta">
        <span className="clip-tile__time">{fmtTimeOfDay(clip.startUtc, clip.tzOffsetMin)}</span>
        <span className="clip-tile__people">
          {clip.people.slice(0, 3).map((p) => (
            <span key={p.id} className="avatar" title={p.name ?? undefined}>
              {initials(p.name, p.id)}
            </span>
          ))}
        </span>
        <span
          className={`clip-tile__backup clip-tile__backup--${clip.backup}`}
          title={BACKUP_LABEL[clip.backup]}
          role="img"
          aria-label={BACKUP_LABEL[clip.backup]}
        >
          {BACKUP_SHORT[clip.backup] && (
            <span className="clip-tile__backup-label">{BACKUP_SHORT[clip.backup]}</span>
          )}
          <span className="clip-tile__backup-dot" />
        </span>
      </div>
    </div>
  );
});
