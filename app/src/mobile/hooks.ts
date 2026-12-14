import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";

export interface Loaded<T> {
  data: T | null;
  error: unknown;
  loading: boolean;
  reload: () => Promise<void>;
}

/** Load when `key` changes; `reload` keeps the old data on screen while it refreshes. */
export function useLoad<T>(load: () => Promise<T>, key: unknown[]): Loaded<T> {
  const [data, setData] = useState<T | null>(null);
  const [error, setError] = useState<unknown>(null);
  const [loading, setLoading] = useState(true);
  const seq = useRef(0);
  const loader = useRef(load);
  useLayoutEffect(() => {
    loader.current = load;
  });
  const reload = useCallback(async () => {
    const n = ++seq.current;
    setLoading(true);
    try {
      const v = await loader.current();
      if (n === seq.current) {
        setData(v);
        setError(null);
      }
    } catch (e) {
      if (n === seq.current) setError(e);
    } finally {
      if (n === seq.current) setLoading(false);
    }
  }, []);
  const k = key.map((v) => (typeof v === "object" ? "" : String(v))).join("|");
  useEffect(() => {
    queueMicrotask(() => void reload());
  }, [reload, k]);
  return { data, error, loading, reload };
}

/** Pull down at the top of `el` to refresh. Returns how far it is pulled (0–1). */
export function usePullToRefresh(
  ref: React.RefObject<HTMLElement | null>,
  onRefresh: () => Promise<void>,
): number {
  const [pull, setPull] = useState(0);
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    let y0: number | null = null;
    let amount = 0;
    const start = (e: TouchEvent) => {
      y0 = el.scrollTop <= 0 && e.touches.length === 1 ? e.touches[0]!.clientY : null;
    };
    const move = (e: TouchEvent) => {
      if (y0 == null) return;
      const dy = e.touches[0]!.clientY - y0;
      amount = Math.max(0, Math.min(1, dy / 90));
      setPull(amount);
    };
    const end = () => {
      if (y0 != null && amount >= 1) void onRefresh();
      y0 = null;
      amount = 0;
      setPull(0);
    };
    el.addEventListener("touchstart", start, { passive: true });
    el.addEventListener("touchmove", move, { passive: true });
    el.addEventListener("touchend", end);
    el.addEventListener("touchcancel", end);
    return () => {
      el.removeEventListener("touchstart", start);
      el.removeEventListener("touchmove", move);
      el.removeEventListener("touchend", end);
      el.removeEventListener("touchcancel", end);
    };
  }, [ref, onRefresh]);
  return pull;
}

/** Remember a scroll position per key for the session (back to a day lands in place). */
export function useScrollMemory(
  ref: React.RefObject<HTMLElement | null>,
  key: string,
  ready: boolean,
) {
  useEffect(() => {
    const el = ref.current;
    if (!el || !ready) return;
    const saved = Number(sessionStorage.getItem(`scroll:${key}`) ?? 0);
    if (saved) el.scrollTop = saved;
    let t = 0;
    const on = () => {
      window.clearTimeout(t);
      t = window.setTimeout(
        () => sessionStorage.setItem(`scroll:${key}`, String(el.scrollTop)),
        100,
      );
    };
    el.addEventListener("scroll", on, { passive: true });
    return () => {
      window.clearTimeout(t);
      el.removeEventListener("scroll", on);
    };
  }, [ref, key, ready]);
}
