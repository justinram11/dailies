import { useEffect, useRef } from "react";

const FOCUSABLE =
  'button:not(:disabled), input:not(:disabled), select:not(:disabled), a[href], [tabindex]:not([tabindex="-1"])';

/** Modal dialog behaviour: Esc closes, Tab stays inside, focus goes to the `[data-autofocus]`
 * control (or the first one) on open and back to where it was on close. */
export function useDialog<T extends HTMLElement>(onClose: () => void) {
  const ref = useRef<T | null>(null);
  const close = useRef(onClose);
  useEffect(() => {
    close.current = onClose;
  }, [onClose]);
  useEffect(() => {
    const el = ref.current;
    const before = document.activeElement as HTMLElement | null;
    const first =
      el?.querySelector<HTMLElement>("[data-autofocus]") ??
      el?.querySelector<HTMLElement>(FOCUSABLE);
    first?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        close.current();
        return;
      }
      if (e.key !== "Tab" || !el) return;
      const items = [...el.querySelectorAll<HTMLElement>(FOCUSABLE)];
      if (!items.length) return;
      const a = items[0]!;
      const z = items[items.length - 1]!;
      const at = document.activeElement;
      if (!el.contains(at)) {
        e.preventDefault();
        a.focus();
      } else if (e.shiftKey && at === a) {
        e.preventDefault();
        z.focus();
      } else if (!e.shiftKey && at === z) {
        e.preventDefault();
        a.focus();
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => {
      window.removeEventListener("keydown", onKey, true);
      before?.focus?.();
    };
  }, []);
  return ref;
}
