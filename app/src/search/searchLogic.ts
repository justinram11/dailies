// Pure helpers for the search bar (P7-T3): chip removal, the sprite tile at a moment,
// snippet trimming, where the partial matches start.
import type { Moment, SnippetPart, ThumbInfo } from "../api";

/** Remove a chip's source text from the query (first occurrence) and tidy the spaces. */
export function removeChip(query: string, source: string): string {
  const i = query.indexOf(source);
  if (i < 0) return query;
  return (query.slice(0, i) + query.slice(i + source.length)).replace(/\s{2,}/g, " ").trim();
}

/** The sprite tile closest to time `t` (seconds), for a thumbnail at the hit. */
export function tileAt(thumbs: ThumbInfo, t: number): number {
  let best = thumbs.posterIndex;
  let bestD = Infinity;
  thumbs.frames.forEach((f, k) => {
    const d = Math.abs((f + 0.5) / thumbs.fps - t);
    if (d < bestD) {
      bestD = d;
      best = k;
    }
  });
  return best;
}

/** Timecode for a card: m:ss, or h:mm:ss past an hour. */
export function shortTimecode(s: number): string {
  const t = Math.max(0, Math.floor(s));
  const h = Math.floor(t / 3600);
  const m = Math.floor((t % 3600) / 60);
  const sec = String(t % 60).padStart(2, "0");
  return h ? `${h}:${String(m).padStart(2, "0")}:${sec}` : `${m}:${sec}`;
}

/** A long snippet is clamped to two lines from its start, which can hide the matched word:
 * drop the text before the first hit down to about `lead` characters (from a word start)
 * behind an ellipsis. Snippets whose hit is already near the start come back unchanged. */
export function focusSnippet(parts: SnippetPart[], lead = 48): SnippetPart[] {
  const first = parts.findIndex((p) => p.hit);
  if (first <= 0) return parts;
  const before = parts
    .slice(0, first)
    .map((p) => p.text)
    .join("");
  if (before.length <= lead) return parts;
  let tail = before.slice(-lead);
  const space = tail.indexOf(" ");
  if (space >= 0 && space < tail.length - 1) tail = tail.slice(space + 1);
  return [{ text: `…${tail}` }, ...parts.slice(first)];
}

/** Index of the first any-word ("partial") result when those all rank after the full
 * matches (relevance order), so one divider can say it; -1 when there are none or they
 * are interleaved (another sort), in which case each card carries its own tag. */
export function partialStart(moments: Pick<Moment, "partial">[]): number {
  const first = moments.findIndex((m) => m.partial);
  if (first < 0) return -1;
  return moments.slice(first).every((m) => m.partial) ? first : -1;
}

/** Example queries for the empty search panel; each shows one part of the syntax. */
export const EXAMPLES: { query: string; hint: string }[] = [
  { query: "microphone", hint: "words anyone said" },
  { query: '"the other microphone"', hint: "exact phrase" },
  { query: "when did we talk about the move", hint: "questions work too" },
  { query: "slow-mo last weekend", hint: "filters on their own" },
  { query: "has:speech yesterday d-log", hint: "speech, dates, profiles" },
  { query: "two mics in november", hint: "mic setup, months" },
];
