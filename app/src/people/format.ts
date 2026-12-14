// Date and time-range labels for the People views.

export function fmtDate(d: string | null): string {
  if (!d) return "";
  const [y, m, day] = d.split("-").map(Number);
  if (!y || !m || !day) return d;
  return new Date(Date.UTC(y, m - 1, day)).toLocaleDateString(undefined, {
    day: "numeric",
    month: "short",
    year: "numeric",
    timeZone: "UTC",
  });
}

/** "2 Oct – 24 Nov 2026": a first–last span without repeating the year when it is shared. */
export function fmtDateSpan(first: string | null, last: string | null): string {
  if (!first) return "";
  if (!last || last === first) return fmtDate(first);
  if (first.slice(0, 4) !== last.slice(0, 4)) return `${fmtDate(first)} – ${fmtDate(last)}`;
  const [y, m, day] = first.split("-").map(Number);
  if (!y || !m || !day) return `${first} – ${fmtDate(last)}`;
  const short = new Date(Date.UTC(y, m - 1, day)).toLocaleDateString(undefined, {
    day: "numeric",
    month: "short",
    timeZone: "UTC",
  });
  return `${short} – ${fmtDate(last)}`;
}

export function fmtRange(t0: number, t1: number): string {
  const f = (t: number) => {
    const s = Math.max(0, Math.floor(t));
    return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
  };
  return `${f(t0)}–${f(t1)}`;
}
