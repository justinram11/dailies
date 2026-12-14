// Hash routes, so the service worker only ever serves one page and the back gesture of a
// standalone PWA (none on iOS) is not needed: every screen has its own back button.
//   #/                  days
//   #/day/2026-11-24    one day
//   #/clip/42?t=3.5     player (t = start time)
//   #/search?q=boats    search
//   #/exports           exports
import { useEffect, useState } from "react";
import { href, parseRoute, type Route } from "./logic";

export type { Route };

/** In-app pushes still on the history stack (sessionStorage survives a reload). */
function depth(): number {
  return Number(sessionStorage.getItem("depth") ?? 0) || 0;
}

export function go(r: Route, replace = false): void {
  const h = href(r);
  if (h === window.location.hash) return;
  if (replace) {
    window.location.replace(h);
  } else {
    sessionStorage.setItem("depth", String(depth() + 1));
    window.location.hash = h;
  }
}

/** Back within the app when it pushed the current screen, else to `fallback` (a cold
 * start on a deep link has nothing to go back to). */
export function back(fallback: Route): void {
  const d = depth();
  if (d > 0) {
    sessionStorage.setItem("depth", String(d - 1));
    window.history.back();
  } else {
    go(fallback, true);
  }
}

export function useRoute(): Route {
  const [route, setRoute] = useState(() => parseRoute(window.location.hash));
  useEffect(() => {
    const on = () => {
      setRoute(parseRoute(window.location.hash));
    };
    window.addEventListener("hashchange", on);
    return () => window.removeEventListener("hashchange", on);
  }, []);
  return route;
}
