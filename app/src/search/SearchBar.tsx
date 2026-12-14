// Global search (P7-T3): a field in the top bar (Ctrl/Cmd+K or "/"), live results in a
// panel under it. Recognised filters show as chips (× removes their text from the query);
// ↑/↓ move through the results (or the example queries while the field is empty), Enter
// or a click opens the clip in the viewer at the moment. Results can be multi-selected by
// clip (the box on a result, Ctrl/Shift-click, Ctrl/Cmd+Enter on the active row): the action
// bar above the list then acts on those clips.
import {
  Fragment,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
} from "react";
import { api, type LibraryClip, type Moment } from "../api";
import { ClipActionBar } from "../clips/ClipActionBar";
import { useClipResult } from "../clips/clipResult";
import { ClipToast } from "../clips/ClipToast";
import { useSelection } from "../clips/useSelection";
import { clipOrder, type Mods } from "../selection";
import { MomentCard } from "./MomentCard";
import { EXAMPLES, partialStart, removeChip } from "./searchLogic";
import { useSearch } from "./useSearch";
import "./SearchBar.css";

interface Props {
  clips: LibraryClip[] | null;
  /** Open `clip` at `t` seconds; `list` is what ‹ › step through (the results' clips). */
  onOpen: (clip: LibraryClip, t: number, list: LibraryClip[]) => void;
  /** The library changed (a batch action, a delete, an Undo): refetch it. */
  onChanged: () => void;
}

const isMac = typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform);

const MORE_SYNTAX = [
  "-word",
  "word*",
  "since 2026-11-01",
  "no speech",
  "longer than 30s",
  "file:0017",
  "lang:zh",
];

const CLOSE_ICON = (
  <svg viewBox="0 0 10 10" width="10" height="10" aria-hidden="true">
    <path d="M2 2l6 6M8 2l-6 6" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" />
  </svg>
);

export function SearchBar({ clips, onOpen, onChanged }: Props) {
  const [query, setQuery] = useState("");
  const [open, setOpen] = useState(false);
  // The row Enter acts on: a result (the first by default), or an example while the field
  // is empty (none until ↓, so Enter in an empty field does nothing).
  const [active, setActive] = useState(-1);
  const input = useRef<HTMLInputElement>(null);
  const root = useRef<HTMLDivElement>(null);
  const list = useRef<HTMLUListElement>(null);
  const panel = useRef<HTMLDivElement>(null);
  const pointer = useRef({ x: -1, y: -1 });
  const { response, answered, loading, error, retry } = useSearch(query);
  const trimmed = query.trim();
  const moments = useMemo(() => (trimmed ? (response?.moments ?? []) : []), [response, trimmed]);
  const byId = useMemo(() => new Map((clips ?? []).map((c) => [c.id, c])), [clips]);
  const stale = trimmed !== answered;
  const rows = trimmed ? moments.length : EXAMPLES.length;
  // Multi-select by clip: the clips in order of first appearance among the results.
  const order = useMemo(() => clipOrder(moments), [moments]);
  const pick = useSelection(order);
  const changed = useCallback(() => {
    retry();
    onChanged();
  }, [retry, onChanged]);
  const toast = useClipResult(changed);
  const evicted = useMemo(
    () => pick.ids.filter((id) => byId.get(id)?.originalState === "evicted"),
    [pick.ids, byId],
  );
  const pinned = useMemo(() => pick.ids.filter((id) => byId.get(id)?.pinned), [pick.ids, byId]);
  const pickMoment = (m: Moment, mods: Mods) => pick.toggle(m.clipId, mods);

  // Ctrl/Cmd+K anywhere, or "/" outside a text field, focuses the search.
  useEffect(() => {
    const onKey = (e: globalThis.KeyboardEvent) => {
      const t = e.target as HTMLElement | null;
      const inField =
        !!t &&
        (t.tagName === "INPUT" ||
          t.tagName === "TEXTAREA" ||
          t.tagName === "SELECT" ||
          t.isContentEditable);
      if ((e.key === "k" || e.key === "K") && (e.ctrlKey || e.metaKey) && !e.altKey) {
        e.preventDefault();
        input.current?.focus();
        input.current?.select();
      } else if (e.key === "/" && !inField && !e.ctrlKey && !e.metaKey && !e.altKey) {
        e.preventDefault();
        input.current?.focus();
        input.current?.select();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  // Close when clicking outside.
  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (root.current && !root.current.contains(e.target as Node)) setOpen(false);
    };
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [open]);

  // The panel is fixed-position and starts under the field, shifted left by CSS (clamp)
  // when the window is too narrow for it there.
  useLayoutEffect(() => {
    if (!open) return;
    const place = () => {
      const r = root.current?.getBoundingClientRect();
      if (r) panel.current?.style.setProperty("--search-left", `${r.left}px`);
    };
    place();
    window.addEventListener("resize", place);
    return () => window.removeEventListener("resize", place);
  }, [open]);

  // Keep the active row in view (the first one: right to the top, past any divider).
  useEffect(() => {
    if (active <= 0) list.current?.scrollTo({ top: 0 });
    else
      list.current
        ?.querySelector<HTMLElement>(`#search-opt-${active}`)
        ?.scrollIntoView({ block: "nearest" });
  }, [active, response]);

  const openMoment = useCallback(
    async (m: Moment) => {
      let clip = byId.get(m.clipId) ?? null;
      if (!clip) clip = await api.libraryClip(m.clipId).catch(() => null);
      if (!clip) return;
      // ‹ › in the viewer step through the results' clips, in result order.
      const seen = new Set<number>();
      const resultClips: LibraryClip[] = [];
      for (const x of moments) {
        const c = byId.get(x.clipId);
        if (c && !seen.has(c.id)) {
          seen.add(c.id);
          resultClips.push(c);
        }
      }
      setOpen(false);
      input.current?.blur();
      onOpen(clip, m.seek, resultClips.length ? resultClips : [clip]);
    },
    [byId, moments, onOpen],
  );

  const setQ = (q: string) => {
    setQuery(q);
    setActive(q.trim() ? 0 : -1);
    setOpen(true);
  };

  const onKeyDown = (e: KeyboardEvent<HTMLInputElement>) => {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      if (open) setActive((a) => Math.min(a + 1, rows - 1));
      else setOpen(true);
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      setActive((a) => Math.max(a - 1, trimmed ? 0 : -1));
    } else if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
      // Ctrl/Cmd+Enter: select the active result's clip (Shift: the range to it).
      e.preventDefault();
      const m = trimmed && open && !stale ? moments[active] : undefined;
      if (m) pickMoment(m, { shift: e.shiftKey });
    } else if (e.key === "Enter") {
      if (!open) setOpen(true);
      else if (!trimmed) {
        const x = EXAMPLES[active];
        if (x) setQ(x.query);
      } else {
        const m = moments[active];
        if (m && !stale) void openMoment(m);
      }
    } else if (e.key === "Escape") {
      e.preventDefault();
      if (open && pick.count > 0) pick.clear();
      else if (open) setOpen(false);
      else if (query) setQuery("");
      else input.current?.blur();
    }
  };

  // Scrolling the list under a resting pointer also fires mousemove: only a real move of
  // the pointer takes the active row away from the keyboard.
  const hover = (i: number, e: { clientX: number; clientY: number }) => {
    if (e.clientX === pointer.current.x && e.clientY === pointer.current.y) return;
    pointer.current = { x: e.clientX, y: e.clientY };
    setActive(i);
  };

  const chips = trimmed ? (response?.query.chips ?? []) : [];
  const notes = trimmed ? (response?.query.notes ?? []) : [];
  const filtersOnly = response?.mode === "filters";
  const firstPartial = partialStart(moments);
  // Why each result matched is always worth saying once results can be said or seen.
  const showWhy = moments.some((m) => (m.signals ?? []).length > 0);
  const refined = !!response?.rewritten && !stale;
  const searching = !!trimmed && !response && !error;
  const activeId = open && active >= 0 && active < rows ? `search-opt-${active}` : undefined;
  const count = error
    ? ""
    : searching
      ? "Searching…"
      : response && response.total > 0
        ? `${response.total} ${filtersOnly ? "clip" : "moment"}${response.total === 1 ? "" : "s"}`
        : "";
  const rewriteHint = response?.rewrite
    ? `Also searched for: ${response.rewrite.text}${response.rewrite.visual ? ` — ${response.rewrite.visual}` : ""}`
    : undefined;
  // Query models still loading: their matches are missing from this answer (useSearch asks
  // again shortly).
  const cold = !stale && !error ? (response?.warming ?? []) : [];
  const coldWhat =
    cold.length === 0
      ? ""
      : cold.includes("text") && cold.includes("image")
        ? "Matches by meaning and by picture"
        : cold.includes("image")
          ? "Matches by picture"
          : "Matches by meaning";

  return (
    <div className={`search${open ? " search--open" : ""}`} ref={root}>
      <div className={`search__field${loading ? " search__field--busy" : ""}`}>
        <svg className="search__icon" viewBox="0 0 16 16" aria-hidden="true">
          <circle cx="7" cy="7" r="4.5" fill="none" stroke="currentColor" strokeWidth="1.5" />
          <path
            d="M10.5 10.5 14 14"
            stroke="currentColor"
            strokeWidth="1.5"
            strokeLinecap="round"
          />
        </svg>
        <span className="search__spinner" aria-hidden="true" />
        <input
          ref={input}
          type="search"
          className="search__input"
          placeholder="Search what was said or seen, dates, slow-mo…"
          aria-label="Search the library"
          role="combobox"
          aria-expanded={open}
          aria-controls="search-panel"
          aria-autocomplete="list"
          aria-activedescendant={activeId}
          spellCheck={false}
          autoComplete="off"
          value={query}
          onChange={(e) => setQ(e.target.value)}
          onFocus={() => {
            setOpen(true);
            // Load the query models now, so the first search has them.
            void api.searchWarm().catch(() => undefined);
          }}
          onMouseDown={() => setOpen(true)}
          onKeyDown={onKeyDown}
        />
        {query ? (
          <button
            className="search__clear"
            aria-label="Clear search"
            title="Clear"
            tabIndex={-1}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => {
              setQ("");
              input.current?.focus();
            }}
          >
            {CLOSE_ICON}
          </button>
        ) : (
          <kbd className="search__kbd">{isMac ? "⌘K" : "Ctrl K"}</kbd>
        )}
      </div>
      {open && (
        <div
          ref={panel}
          className="search__panel"
          id="search-panel"
          role="dialog"
          aria-label={trimmed ? "Search results" : "Search examples"}
          onKeyDown={(e) => {
            // Esc in the action bar (focus left the field): clear the selection, then close.
            if (e.key !== "Escape" || e.defaultPrevented) return;
            e.preventDefault();
            if (pick.count > 0) pick.clear();
            else {
              setOpen(false);
              input.current?.focus();
            }
          }}
        >
          {!trimmed ? (
            <div className="search__hints">
              <p className="search__label">Try</p>
              <ul ref={list} className="search__examples" role="listbox" aria-label="Examples">
                {EXAMPLES.map((x, i) => (
                  <li
                    key={x.query}
                    id={`search-opt-${i}`}
                    role="option"
                    aria-selected={i === active}
                    className={`search__example${i === active ? " search__example--active" : ""}`}
                    onMouseDown={(e) => e.preventDefault()}
                    onMouseMove={(e) => hover(i, e)}
                    onClick={() => setQ(x.query)}
                  >
                    <code>{x.query}</code>
                    <span className="search__example-hint">{x.hint}</span>
                  </li>
                ))}
              </ul>
              <p className="search__label">Also understood</p>
              <p className="search__syntax">
                {MORE_SYNTAX.map((x) => (
                  <code key={x}>{x}</code>
                ))}
              </p>
            </div>
          ) : (
            <>
              <div className="search__head" hidden={!chips.length && !count}>
                {chips.length > 0 && (
                  <ul className="search__chips" aria-label="Filters read from your search">
                    {chips.map((c, i) => (
                      <li
                        key={`${c.kind}-${i}`}
                        className={`search__chip search__chip--${c.kind}`}
                        title={`From “${c.source}”`}
                      >
                        <span>{c.label}</span>
                        <button
                          className="search__chip-x"
                          aria-label={`Remove filter ${c.label}`}
                          tabIndex={-1}
                          onMouseDown={(e) => e.preventDefault()}
                          onClick={() => setQ(removeChip(query, c.source))}
                        >
                          {CLOSE_ICON}
                        </button>
                      </li>
                    ))}
                  </ul>
                )}
                <span className="search__count tabular" aria-live="polite">
                  {count}
                </span>
                {refined && count && (
                  <span className="search__refined" title={rewriteHint}>
                    <svg viewBox="0 0 12 12" width="11" height="11" aria-hidden="true">
                      <path
                        d="M6 .5 7.3 4.7 11.5 6 7.3 7.3 6 11.5 4.7 7.3.5 6l4.2-1.3z"
                        fill="currentColor"
                      />
                    </svg>
                    <span className="search__refined-label">Refined</span>
                    {response?.rewrite?.text && (
                      <span className="search__refined-text">
                        also searched “{response.rewrite.text}”
                      </span>
                    )}
                  </span>
                )}
              </div>
              {cold.length > 0 && (
                <p className="search__note search__note--busy" role="status">
                  <span className="search__note-spinner" aria-hidden="true" />
                  <span>
                    Still loading the search models. {coldWhat} will appear here in a moment.
                  </span>
                </p>
              )}
              {notes.map((n) => (
                <p key={n} className="search__note">
                  <svg viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">
                    <circle cx="8" cy="8" r="6.25" fill="none" stroke="currentColor" />
                    <path d="M8 7.25v4" stroke="currentColor" strokeWidth="1.5" />
                    <circle cx="8" cy="5" r="0.9" fill="currentColor" />
                  </svg>
                  <span>{n}</span>
                </p>
              ))}
              {error && (
                <div className="alert search__error" role="alert">
                  <div>
                    <p className="search__error-title">The search didn’t run</p>
                    <p className="search__error-detail">{error.replace(/^Error:\s*/, "")}</p>
                  </div>
                  <button onMouseDown={(e) => e.preventDefault()} onClick={retry}>
                    Try again
                  </button>
                </div>
              )}
              {searching && (
                <ul className="search__results" aria-hidden="true">
                  {[0, 1, 2].map((i) => (
                    <li key={i} className="search__ghost">
                      <span className="skeleton search__ghost-thumb" />
                      <span className="search__ghost-lines">
                        <span className="skeleton" />
                        <span className="skeleton" />
                      </span>
                    </li>
                  ))}
                </ul>
              )}
              {response && moments.length === 0 && !error && (
                <div className={`search__empty${stale ? " search__empty--stale" : ""}`}>
                  <p className="search__empty-title">
                    {response.mode === "empty"
                      ? "Type a word to search"
                      : filtersOnly
                        ? "No clips match these filters"
                        : cold.length > 0
                          ? "Nothing has these words"
                          : "Nothing said or seen matches"}
                  </p>
                  <p className="search__empty-hint">
                    {response.mode === "empty"
                      ? "Nothing in this search is a word or a filter."
                      : filtersOnly
                        ? "Remove a filter above to widen the search."
                        : cold.length > 0
                          ? `${coldWhat} are still loading.`
                          : `Try other words, or describe what the scene looks like${chips.length ? ", or remove a filter" : ""}.`}
                  </p>
                </div>
              )}
              {moments.length > 0 && (
                <ul
                  ref={list}
                  className={`search__results${stale ? " search__results--stale" : ""}${refined ? " search__results--refined" : ""}`}
                  role="listbox"
                  aria-label={filtersOnly ? "Clips" : "Moments"}
                  aria-multiselectable="true"
                >
                  {moments.map((m, i) => (
                    <Fragment key={`${m.clipId}-${m.t0}`}>
                      {i === firstPartial && (
                        <li className="search__divider" role="presentation">
                          {i === 0
                            ? "Nothing has all of these words. With some of them:"
                            : "With only some of these words"}
                        </li>
                      )}
                      <MomentCard
                        id={`search-opt-${i}`}
                        moment={m}
                        clip={byId.get(m.clipId) ?? null}
                        active={i === active}
                        showSources={showWhy}
                        showPartial={firstPartial < 0}
                        picked={pick.has(m.clipId)}
                        selecting={pick.count > 0}
                        onPick={(mods) => pickMoment(m, mods)}
                        onHover={(e) => hover(i, e)}
                        onOpen={() => void openMoment(m)}
                      />
                    </Fragment>
                  ))}
                  {response && response.total > moments.length && (
                    <li className="search__more" role="presentation">
                      The first {moments.length} of {response.total}. Add a word or a filter to
                      narrow it down.
                    </li>
                  )}
                </ul>
              )}
              {pick.count > 0 && (
                <ClipActionBar
                  ids={pick.ids}
                  total={pick.total}
                  evicted={evicted}
                  pinned={pinned}
                  onAll={pick.all}
                  onNone={pick.clear}
                  onChanged={changed}
                  onResult={toast.show}
                  hint="Ctrl-click or Ctrl+Enter: select · Shift: a range · Esc: clear"
                />
              )}
            </>
          )}
          <div className="search__foot" aria-hidden="true">
            {rows > 0 && (
              <>
                <span>
                  <kbd>↑</kbd> <kbd>↓</kbd> move
                </span>
                <span>
                  <kbd>Enter</kbd>{" "}
                  {!trimmed
                    ? "use the example"
                    : filtersOnly
                      ? "open the clip"
                      : "open at the moment"}
                </span>
              </>
            )}
            {rows > 0 && trimmed && (
              <span>
                <kbd>{isMac ? "⌘" : "Ctrl"}</kbd> <kbd>Enter</kbd> select
              </span>
            )}
            <span>
              <kbd>Esc</kbd> {pick.count > 0 ? "clear the selection" : "close"}
            </span>
          </div>
        </div>
      )}
      <ClipToast result={toast.result} onUndo={toast.undo} onDismiss={toast.dismiss} />
    </div>
  );
}
