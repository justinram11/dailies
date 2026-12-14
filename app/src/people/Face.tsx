// Shared People pieces (P6-T4): a face crop, a person's avatar, the seen/heard label,
// the undo bar and the inline "name this" form.
import { useId, useState, type ReactNode } from "react";
import { faceUrl, type FaceRef, type Source } from "../api";
import { useMedia } from "../media";

/** A face crop (square). Faces on a screen or in a photo get a corner mark. */
export function FaceImg({
  face,
  size = 64,
  title,
}: {
  face: FaceRef | null;
  size?: number;
  title?: string;
}) {
  const { access } = useMedia();
  const url = face && access ? faceUrl(access, face) : null;
  return (
    <span
      className={`face${face?.suspect ? " face--suspect" : ""}`}
      style={{ width: size, height: size }}
      title={
        title ??
        (face?.suspect === "screen"
          ? "On a screen or in a picture frame: never named automatically"
          : face?.suspect === "static"
            ? "Doesn't move (a photo or poster): never named automatically"
            : undefined)
      }
    >
      {url ? <img src={url} alt="" loading="lazy" draggable={false} /> : null}
    </span>
  );
}

/** Initials for people without a face (heard only, or the operator). */
export function Avatar({
  name,
  face,
  size = 64,
}: {
  name: string | null;
  face: FaceRef | null;
  size?: number;
}) {
  if (face) return <FaceImg face={face} size={size} />;
  const initials =
    (name ?? "?")
      .split(/\s+/)
      .filter(Boolean)
      .slice(0, 2)
      .map((w) => w[0]?.toUpperCase())
      .join("") || "?";
  return (
    <span className="face face--initials" style={{ width: size, height: size }} aria-hidden="true">
      {initials}
    </span>
  );
}

/** "Seen", "Heard" or "Seen + heard" as a quiet tag with a glyph. */
export function SourceTag({ source }: { source: Source | null }) {
  if (!source) return null;
  const seen = source.includes("seen");
  const heard = source.includes("heard");
  return (
    <span
      className="source-tag"
      title={
        seen && heard
          ? "Recognised by face and by voice"
          : seen
            ? "Recognised by face"
            : "Recognised by voice"
      }
    >
      {seen && (
        <svg viewBox="0 0 16 16" width="12" height="12" aria-hidden="true">
          <path
            d="M1 8s2.6-4.5 7-4.5S15 8 15 8s-2.6 4.5-7 4.5S1 8 1 8z"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.4"
          />
          <circle cx="8" cy="8" r="2" fill="currentColor" />
        </svg>
      )}
      {heard && (
        <svg viewBox="0 0 16 16" width="12" height="12" aria-hidden="true">
          <path d="M2 6h3l4-3v10l-4-3H2z" fill="currentColor" />
          <path d="M11.5 5.5a3.5 3.5 0 010 5" fill="none" stroke="currentColor" strokeWidth="1.4" />
        </svg>
      )}
      {seen && heard ? "Seen + heard" : seen ? "Seen" : "Heard"}
    </span>
  );
}

/** A one-line "type a name" form; `known` names autocomplete. */
export function NameForm({
  placeholder = "Name…",
  known,
  onName,
  busy,
  children,
}: {
  placeholder?: string;
  known: { id: number; name: string | null }[];
  onName: (v: { personId?: number; name?: string }) => void;
  busy?: boolean;
  children?: ReactNode;
}) {
  const [text, setText] = useState("");
  const listId = useId();
  const submit = () => {
    const t = text.trim();
    if (!t) return;
    const hit = known.find((k) => (k.name ?? "").toLowerCase() === t.toLowerCase());
    onName(hit ? { personId: hit.id } : { name: t });
    setText("");
  };
  return (
    <form
      className="name-form"
      onSubmit={(e) => {
        e.preventDefault();
        submit();
      }}
    >
      <input
        type="text"
        value={text}
        placeholder={placeholder}
        list={listId}
        aria-label={placeholder}
        onChange={(e) => setText(e.target.value)}
        disabled={busy}
      />
      <datalist id={listId}>
        {known.map((k) => (
          <option key={k.id} value={k.name ?? ""} />
        ))}
      </datalist>
      <button type="submit" disabled={busy || !text.trim()}>
        Name
      </button>
      {children}
    </form>
  );
}

export interface LastAction {
  text: string;
  auditId: number | null;
}

/** The result of the last action, with Undo: a toast pinned to the bottom of the page (it
 * stays in view wherever the action was taken) until the next action or Dismiss. Rendered
 * last in the page; the live region is always present so the message is announced. */
export function UndoBar({
  last,
  onUndo,
  onDismiss,
  error,
}: {
  last: LastAction | null;
  onUndo: (auditId: number) => void;
  onDismiss?: () => void;
  error: string | null;
}) {
  return (
    <div className="people__toast" role="status" aria-live="polite">
      {error ? (
        <p className="people__status people__status--error">
          <span className="people__status-text">{error}</span>
          {onDismiss && (
            <button className="button--quiet" onClick={onDismiss} aria-label="Dismiss">
              ✕
            </button>
          )}
        </p>
      ) : last ? (
        <p className="people__status">
          <span className="people__status-text">{last.text}</span>
          {last.auditId != null && (
            <button className="button--primary" onClick={() => onUndo(last.auditId!)}>
              Undo
            </button>
          )}
          {onDismiss && (
            <button className="button--quiet" onClick={onDismiss} aria-label="Dismiss">
              ✕
            </button>
          )}
        </p>
      ) : null}
    </div>
  );
}
