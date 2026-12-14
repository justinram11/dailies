// The result of a clip action ("Tagged 12 clips", with the audit id for Undo) and its state.
import { useCallback, useState } from "react";
import { api, type DeleteOutcome } from "../api";
import { fmtBytes, plural } from "../format";

export interface ClipResult {
  text: string;
  /** Undo id (null: nothing to undo). */
  auditId: number | null;
  error?: boolean;
}

/** The toast's state; `onChanged` runs after an Undo (refetch what is shown). */
export function useClipResult(onChanged: () => void) {
  const [result, setResult] = useState<ClipResult | null>(null);
  const show = useCallback((r: ClipResult | null) => setResult(r), []);
  const fail = useCallback(
    (e: unknown) =>
      setResult({ text: String(e).replace(/^Error:\s*/, ""), auditId: null, error: true }),
    [],
  );
  const undo = useCallback(
    (auditId: number) => {
      api
        .undoChange(auditId)
        .then(() => {
          setResult({ text: "Undone.", auditId: null });
          onChanged();
        })
        .catch(fail);
    },
    [onChanged, fail],
  );
  return { result, show, fail, undo, dismiss: () => setResult(null) };
}

export function deleteResult(o: DeleteOutcome, purge: boolean): ClipResult {
  if (!purge) {
    const n = o.deleted.length;
    return {
      text: `Removed ${plural(n, "clip")}. ${n === 1 ? "It is" : "They are"} in Recently deleted.`,
      auditId: o.auditId,
    };
  }
  const n = o.purged.length;
  const skipped = o.skipped.length ? ` ${plural(o.skipped.length, "clip")} skipped.` : "";
  return {
    text: `Deleted the footage of ${plural(n, "clip")} (${fmtBytes(o.freedBytes)} freed).${skipped}`,
    auditId: null,
  };
}
