// Who is in a clip (P6): named people seen and/or heard, with their time ranges (click to
// seek), and the clip's unnamed faces. Naming happens on the People page.
import type { ClipDetail } from "../api";
import { Avatar, SourceTag } from "../people/Face";
import { fmtRange } from "../people/format";
import "../people/People.css";

export function CastPanel({
  detail,
  onSeek,
  onPerson,
}: {
  detail: ClipDetail;
  onSeek: (t: number) => void;
  onPerson?: (id: number) => void;
}) {
  const cast = detail.cast ?? [];
  const named = cast.filter((c) => c.person_id != null);
  const unnamed = cast.filter((c) => c.person_id == null);
  return (
    <section className="panel-section">
      <h3>People</h3>
      {cast.length === 0 && <p className="muted">Nobody recognised in this clip.</p>}
      {named.length > 0 && (
        <ul className="cast">
          {named.map((c) => (
            <li key={`p${c.person_id}`} className="cast__row">
              <Avatar name={c.name} face={c.face} size={40} />
              <div className="cast__who">
                <span className="cast__head">
                  <button
                    className="cast__name"
                    onClick={() => c.person_id != null && onPerson?.(c.person_id)}
                    title="Open their page"
                  >
                    {c.name ?? `Person ${c.person_id}`}
                  </button>
                  {c.is_operator && <span className="badge badge--quiet">Operator</span>}
                  <SourceTag source={c.source} />
                </span>
                <span className="appearance__ranges">
                  {c.ranges.slice(0, 6).map((r, i) => (
                    <button
                      key={i}
                      className={`range range--${r.source}`}
                      onClick={() => onSeek(r.t0)}
                      title={`${r.source === "seen" ? "Seen" : "Heard"}: jump here`}
                    >
                      {fmtRange(r.t0, r.t1)}
                    </button>
                  ))}
                  {c.ranges.length > 6 && <span className="muted">+{c.ranges.length - 6}</span>}
                </span>
              </div>
            </li>
          ))}
        </ul>
      )}
      {unnamed.length > 0 && (
        <>
          <p className="cast__sub">
            {unnamed.length} unnamed {unnamed.length === 1 ? "face" : "faces"}
            <span className="muted"> · name them in People</span>
          </p>
          <ul className="cast cast--unnamed">
            {unnamed.map((c) => (
              <li key={`f${c.face_cluster_id}`} className="cast__row">
                <Avatar name={null} face={c.face} size={40} />
                <span className="appearance__ranges">
                  {c.ranges.slice(0, 4).map((r, i) => (
                    <button
                      key={i}
                      className="range"
                      onClick={() => onSeek(r.t0)}
                      title="Seen: jump here"
                    >
                      {fmtRange(r.t0, r.t1)}
                    </button>
                  ))}
                  {c.ranges.length > 4 && <span className="muted">+{c.ranges.length - 4}</span>}
                </span>
              </li>
            ))}
          </ul>
        </>
      )}
    </section>
  );
}
