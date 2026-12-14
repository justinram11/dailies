// Search (P12-T5): the desktop's hybrid search; a result opens the player at its moment.
import { useState, type FormEvent } from "react";
import { fmtDateShort, fmtTimecode } from "../format";
import type { SnippetPart } from "../api";
import { usePhone } from "./context";
import { useLoad } from "./hooks";
import { back, go } from "./router";
import { Icon, Problem, Spinner, TopBar } from "./ui";

function Parts({ parts }: { parts: SnippetPart[] }) {
  return (
    <>
      {parts.map((p, i) => (p.hit ? <mark key={i}>{p.text}</mark> : <span key={i}>{p.text}</span>))}
    </>
  );
}

export function SearchScreen({ q }: { q: string }) {
  const { backend } = usePhone();
  const [text, setText] = useState(q);
  const res = useLoad(() => (q ? backend.search(q) : Promise.resolve(null)), [backend, q]);

  const submit = (e: FormEvent) => {
    e.preventDefault();
    const t = text.trim();
    if (t && t !== q) go({ name: "search", q: t }, true);
    (document.activeElement as HTMLElement | null)?.blur();
  };

  return (
    <div className="m-screen">
      <TopBar title="Search" onBack={() => back({ name: "days" })} />
      <div className="m-scroll">
        <form className="m-search" onSubmit={submit} role="search">
          <Icon name="search" />
          <input
            type="search"
            enterKeyHint="search"
            placeholder="Search what was said or seen"
            value={text}
            onChange={(e) => setText(e.target.value)}
            aria-label="Search"
            autoFocus={!q}
          />
        </form>
        {res.error != null && <Problem error={res.error} onRetry={() => void res.reload()} />}
        {res.loading && <Spinner label="Searching" />}
        {res.data && !res.loading && res.data.moments.length === 0 && (
          <p className="m-empty">Nothing found for “{q}”.</p>
        )}
        <ul className="m-results">
          {res.data?.moments.map((m) => (
            <li key={`${m.clipId}-${m.t0}`}>
              <button
                className="m-result"
                onClick={() => go({ name: "clip", id: m.clipId, t: m.seek })}
              >
                <span className="m-result__when">
                  {m.clip.localDate ? fmtDateShort(m.clip.localDate) : "Unknown date"} ·{" "}
                  {fmtTimecode(m.seek)}
                </span>
                {m.snippet.length > 0 && (
                  <span className="m-result__said">
                    “<Parts parts={m.snippet} />”
                  </span>
                )}
                {m.caption.length > 0 && (
                  <span className="m-result__seen">
                    <Parts parts={m.caption} />
                  </span>
                )}
              </button>
            </li>
          ))}
        </ul>
      </div>
    </div>
  );
}
