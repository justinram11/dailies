// The result of the last clip action ("Tagged 12 clips · Undo"), pinned to the bottom of the
// window until the next action or Dismiss. Shared by the Library grid, the search results and
// Recently deleted. The live region is always rendered so each message is announced.
import type { ClipResult } from "./clipResult";

export function ClipToast({
  result,
  onUndo,
  onDismiss,
}: {
  result: ClipResult | null;
  onUndo: (auditId: number) => void;
  onDismiss: () => void;
}) {
  return (
    <div className="clip-toast" role="status" aria-live="polite">
      {result && (
        <p className={`clip-toast__box${result.error ? " clip-toast__box--error" : ""}`}>
          <span className="clip-toast__text">{result.text}</span>
          {result.auditId != null && (
            <button className="button--primary" onClick={() => onUndo(result.auditId!)}>
              Undo
            </button>
          )}
          <button className="button--quiet" onClick={onDismiss} aria-label="Dismiss">
            ✕
          </button>
        </p>
      )}
    </div>
  );
}
