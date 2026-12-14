// Live search: debounced, newest answer wins (an older, slower response never replaces a
// newer one). Two follow-ups never delay the first answer:
// - refine: a query of 3+ words is asked again with the LLM rewrite once the user pauses;
//   the server answers at once without it unless the model is loaded and idle (≤ 1.5 s),
//   and the results are replaced only if it actually rewrote the query (M4, P7-T1);
// - warming: when the query models were still loading, the same query runs once more a
//   moment later so the scene matches appear.
import { useCallback, useEffect, useRef, useState } from "react";
import { api, type SearchResponse } from "../api";

const DEBOUNCE_MS = 120;
/** Ask for the LLM rewrite only after the user has paused this long. */
const REFINE_AFTER_MS = 600;
const REFINE_MIN_WORDS = 3;
const WARMING_RETRY_MS = 2500;

export interface SearchState {
  response: SearchResponse | null;
  /** The query the shown response answers. */
  answered: string;
  loading: boolean;
  error: string | null;
  /** Run the current query again (after an error). */
  retry: () => void;
}

export function useSearch(query: string): SearchState {
  const [attempt, setAttempt] = useState(0);
  const [state, setState] = useState<Omit<SearchState, "retry">>({
    response: null,
    answered: "",
    loading: false,
    error: null,
  });
  const seq = useRef(0);

  useEffect(() => {
    const q = query.trim();
    const id = ++seq.current;
    const timers: number[] = [];
    const later = (ms: number, f: () => void) => timers.push(window.setTimeout(f, ms));
    const current = () => id === seq.current;
    const refine = () => {
      if (q.split(/\s+/).length < REFINE_MIN_WORDS) return;
      later(REFINE_AFTER_MS, () => {
        api
          .search(q, 50, 0, true)
          .then((response) => {
            if (current() && response.rewritten) {
              setState({ response, answered: q, loading: false, error: null });
            }
          })
          .catch(() => undefined);
      });
    };
    later(q ? DEBOUNCE_MS : 0, () => {
      if (!q) {
        setState({ response: null, answered: "", loading: false, error: null });
        return;
      }
      setState((s) => ({ ...s, loading: true, error: null }));
      api
        .search(q)
        .then((response) => {
          if (!current()) return;
          setState({ response, answered: q, loading: false, error: null });
          if (response.warming?.length) {
            later(WARMING_RETRY_MS, () => {
              api
                .search(q)
                .then((r) => {
                  if (current())
                    setState({ response: r, answered: q, loading: false, error: null });
                  refine();
                })
                .catch(() => undefined);
            });
          } else {
            refine();
          }
        })
        .catch((e: unknown) => {
          if (current()) {
            setState((s) => ({ ...s, loading: false, error: String(e) }));
          }
        });
    });
    return () => timers.forEach((t) => window.clearTimeout(t));
  }, [query, attempt]);

  const retry = useCallback(() => setAttempt((n) => n + 1), []);
  return { ...state, retry };
}
