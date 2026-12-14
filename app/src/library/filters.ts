// Library filters (P3-T4): date range, person, profile, has-speech, backup state. Pure, so
// 10k clips filter on the client in a few milliseconds.
import type { ColorProfile, LibraryClip } from "../api";

export interface Filters {
  from: string; // YYYY-MM-DD or ""
  to: string;
  profiles: ColorProfile[]; // empty = all
  personId: number | null;
  speech: "any" | "yes" | "no";
  backup: "any" | "backed_up" | "not_backed_up";
  text: string;
}

export const EMPTY_FILTERS: Filters = {
  from: "",
  to: "",
  profiles: [],
  personId: null,
  speech: "any",
  backup: "any",
  text: "",
};

export function isFiltered(f: Filters): boolean {
  return (
    f.from !== "" ||
    f.to !== "" ||
    f.profiles.length > 0 ||
    f.personId != null ||
    f.speech !== "any" ||
    f.backup !== "any" ||
    f.text.trim() !== ""
  );
}

export function applyFilters(clips: LibraryClip[], f: Filters): LibraryClip[] {
  if (!isFiltered(f)) return clips;
  const text = f.text.trim().toLowerCase();
  return clips.filter((c) => {
    const d = c.localDate ?? "";
    if (f.from && d < f.from) return false;
    if (f.to && d > f.to) return false;
    if (f.profiles.length && !f.profiles.includes(c.colorProfile)) return false;
    if (f.personId != null && !c.people.some((p) => p.id === f.personId)) return false;
    if (f.speech === "yes" && c.hasSpeech !== true) return false;
    if (f.speech === "no" && c.hasSpeech !== false) return false;
    if (f.backup === "backed_up" && c.backup !== "backed_up") return false;
    if (f.backup === "not_backed_up" && c.backup === "backed_up") return false;
    if (text && !c.originalName.toLowerCase().includes(text)) return false;
    return true;
  });
}

/** People that appear anywhere in the library, for the person filter. */
export function peopleIn(clips: LibraryClip[]): { id: number; name: string }[] {
  const m = new Map<number, string>();
  for (const c of clips) for (const p of c.people) m.set(p.id, p.name ?? `Person ${p.id}`);
  return [...m].map(([id, name]) => ({ id, name })).sort((a, b) => a.name.localeCompare(b.name));
}
