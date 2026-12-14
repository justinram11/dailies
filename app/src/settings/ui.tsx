// Small shared pieces of the Settings, Backup and first-run screens (M7 design pass):
// line icons, a labelled meter and a state pill. Styles: the "Shared" block of Settings.css.
import type { ReactNode } from "react";

export type Tone = "ok" | "warn" | "error" | "accent" | "neutral";

const PATHS: Record<string, ReactNode> = {
  check: <path d="M3.5 8.5l3 3 6-7" />,
  warn: (
    <>
      <path d="M8 2.2l6.2 11H1.8z" />
      <path d="M8 6.6v3.2M8 11.6v.4" />
    </>
  ),
  error: (
    <>
      <circle cx="8" cy="8" r="6" />
      <path d="M8 4.8v3.8M8 10.8v.4" />
    </>
  ),
  cloud: <path d="M4.6 12.5h7a3.2 3.2 0 0 0 .4-6.37A4.3 4.3 0 0 0 3.8 7.3a2.7 2.7 0 0 0 .8 5.2z" />,
  down: <path d="M8 2.5v8.5M4.5 7.8L8 11.3l3.5-3.5M3 13.5h10" />,
  up: <path d="M8 13.5V5M4.5 8.2L8 4.7l3.5 3.5M3 2.5h10" />,
  remove: <path d="M3 4.5h10M6.2 4.5V3h3.6v1.5M4.5 4.5l.6 8.5h5.8l.6-8.5" />,
  folder: <path d="M1.8 4.2h4.4l1.4 1.6h6.6v7H1.8z" />,
  card: (
    <>
      <path d="M4 1.8h5.6L12.5 5v9.2H4z" />
      <path d="M6.2 4v2M8 4v2" />
    </>
  ),
  browser: (
    <>
      <rect x="1.8" y="2.8" width="12.4" height="10.4" rx="1.4" />
      <path d="M1.8 5.8h12.4" />
    </>
  ),
};

/** A 16 px outline icon in the current text colour. Decorative: the words beside it say it. */
export function Icon({ name, size = 16 }: { name: keyof typeof PATHS; size?: number }) {
  return (
    <svg
      className="icon"
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.5"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      {PATHS[name]}
    </svg>
  );
}

/** A progress bar that can be read: `label` is what a screen reader hears. */
export function Meter({
  value,
  max,
  tone = "accent",
  label,
}: {
  value: number;
  max: number;
  tone?: Tone;
  label: string;
}) {
  const pct = max > 0 ? Math.min(100, Math.max(0, (value / max) * 100)) : 0;
  return (
    <div
      className={`meter meter--${tone}`}
      role="progressbar"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={Math.round(pct)}
    >
      <div className="meter__fill" style={{ width: `${pct}%` }} />
    </div>
  );
}

/** A state in a word, with a dot: "Up to date", "Uploading", "Needs attention". */
export function Pill({ tone, children }: { tone: Tone; children: ReactNode }) {
  return <span className={`pill pill--${tone}`}>{children}</span>;
}
