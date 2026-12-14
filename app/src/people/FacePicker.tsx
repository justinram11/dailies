// Face multi-select pieces (People group dialog, person page): a selectable face tile and the
// "n selected · Select all · Select none" bar. The selection itself lives in
// useFaceSelection (keyed by track id).
import type { ReactNode } from "react";
import type { FaceRef } from "../api";
import { FaceImg } from "./Face";
import type { Mods } from "./selection";

/** A face with a checkbox. Click (or Space on the checkbox) selects; Shift-click selects the
 * range from the last face clicked; Ctrl / Cmd-click adds or removes one. With `onOpen`, a
 * plain click opens the face instead while nothing is selected (`selecting` false). */
export function PickFace({
  face,
  on,
  label,
  size = 88,
  selecting = true,
  onPick,
  onOpen,
}: {
  face: FaceRef;
  on: boolean;
  label: string;
  size?: number;
  selecting?: boolean;
  onPick: (m: Mods) => void;
  onOpen?: () => void;
}) {
  return (
    <label
      className={`pick${on ? " pick--on" : ""}`}
      title={
        onOpen && !selecting
          ? "Open the clip here (Ctrl-click or the box to select)"
          : "Select (Shift-click for a range, Ctrl-click to add or remove one)"
      }
      onClick={(e) => {
        // The checkbox handles its own clicks; a click on the picture doesn't reach it.
        e.preventDefault();
        const mod = e.shiftKey || e.ctrlKey || e.metaKey;
        if (onOpen && !selecting && !mod) onOpen();
        else onPick({ shift: e.shiftKey, toggle: true });
      }}
    >
      <input
        type="checkbox"
        aria-label={label}
        checked={on}
        onChange={() => {}}
        onClick={(e) => {
          e.stopPropagation();
          onPick({ shift: e.shiftKey, toggle: true });
        }}
      />
      <FaceImg face={face} size={size} />
    </label>
  );
}

/** How many faces are selected, Select all / none, and the actions for them. */
export function SelectBar({
  count,
  total,
  onAll,
  onNone,
  children,
}: {
  count: number;
  total: number;
  onAll: () => void;
  onNone: () => void;
  children?: ReactNode;
}) {
  return (
    <div className="select-bar" role="toolbar" aria-label="Selected faces">
      <span className="select-bar__count tabular" aria-live="polite">
        {count === 0 ? "None selected" : `${count} of ${total} selected`}
      </span>
      <button className="button--quiet" onClick={onAll} disabled={total === 0 || count === total}>
        Select all
      </button>
      <button className="button--quiet" onClick={onNone} disabled={count === 0}>
        Select none
      </button>
      {children && <span className="select-bar__actions">{children}</span>}
      <span className="select-bar__hint muted">
        Shift-click: a range · Ctrl-click: one more · Esc: clear
      </span>
    </div>
  );
}
