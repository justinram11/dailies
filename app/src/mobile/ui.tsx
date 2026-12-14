// Small shared pieces of the phone screens.
import type { ReactNode } from "react";
import type { ColorProfile } from "./api";
import { ApiError } from "./api";
import { PROFILE_LABEL } from "../format";

export function TopBar({
  title,
  subtitle,
  onBack,
  right,
}: {
  title: ReactNode;
  subtitle?: ReactNode;
  onBack?: () => void;
  right?: ReactNode;
}) {
  return (
    <header className="m-top">
      {onBack ? (
        <button className="m-icon-btn" onClick={onBack} aria-label="Back">
          <Icon name="back" />
        </button>
      ) : (
        <span className="m-top__spacer" />
      )}
      <div className="m-top__title">
        <h1>{title}</h1>
        {subtitle && <p>{subtitle}</p>}
      </div>
      <div className="m-top__right">{right}</div>
    </header>
  );
}

export function Problem({ error, onRetry }: { error: unknown; onRetry?: () => void }) {
  const offline = error instanceof ApiError && error.offline;
  const forbidden = error instanceof ApiError && error.status === 403;
  return (
    <div className="m-problem" role="alert">
      <p className="m-problem__title">
        {offline
          ? "Can't reach your PC"
          : forbidden
            ? "This login isn't allowed"
            : "Something went wrong"}
      </p>
      <p className="m-problem__body">
        {offline
          ? "Check that the PC is on, Dailies is running, and Tailscale is connected on both."
          : error instanceof Error
            ? error.message
            : String(error)}
      </p>
      {onRetry && (
        <button className="m-btn" onClick={onRetry}>
          Try again
        </button>
      )}
    </div>
  );
}

export function Spinner({ label }: { label?: string }) {
  return (
    <div className="m-spinner" role="status">
      <span className="m-spinner__dot" />
      {label && <span>{label}</span>}
    </div>
  );
}

export function ProfileDot({ profile }: { profile: ColorProfile }) {
  return (
    <span
      className={`m-profile m-profile--${profile}`}
      title={PROFILE_LABEL[profile]}
      aria-label={PROFILE_LABEL[profile]}
    />
  );
}

const PATHS: Record<string, string> = {
  back: "M15 5l-7 7 7 7",
  search: "M11 4a7 7 0 1 0 0 14a7 7 0 1 0 0-14zM16.2 16.2L21 21",
  play: "M8 5v14l11-7z",
  pause: "M7 5h4v14H7zM13 5h4v14h-4z",
  share: "M12 3v12M7 8l5-5 5 5M5 13v6h14v-6",
  download: "M12 4v11M7 10l5 5 5-5M5 20h14",
  exports: "M4 6h16M4 12h16M4 18h10",
  close: "M6 6l12 12M18 6L6 18",
  trash: "M5 7h14M10 7V4h4v3M7 7l1 13h8l1-13",
  refresh: "M20 12a8 8 0 1 1-2.3-5.7M20 4v5h-5",
};

export function Icon({ name }: { name: keyof typeof PATHS | string }) {
  const filled = name === "play" || name === "pause";
  return (
    <svg className="m-icon" viewBox="0 0 24 24" aria-hidden="true">
      <path
        d={PATHS[name] ?? ""}
        fill={filled ? "currentColor" : "none"}
        stroke={filled ? "none" : "currentColor"}
        strokeWidth={2}
        strokeLinecap="round"
        strokeLinejoin="round"
        fillRule="evenodd"
      />
    </svg>
  );
}
