// Inline colour-profile correction (P2-T4 override): the camera tag is the source of truth
// (D15), so this is for files without it or a wrong heuristic guess. Changing it redoes the
// clip's thumbnails (and the proxy if HLG tone-mapping changes).
import type { ColorProfile, LibraryClip } from "../api";
import { PROFILE_LABEL } from "../format";

const PROFILES: ColorProfile[] = ["dlog", "dlog2", "hlg", "rec709", "unknown"];

const SOURCE_LABEL: Record<string, string> = {
  metadata: "from the camera tag",
  heuristic: "guessed from the picture (unconfirmed)",
  user: "set by you",
};

interface Props {
  clip: LibraryClip;
  onSet: (p: ColorProfile) => void;
}

export function ProfileControl({ clip, onSet }: Props) {
  return (
    <section className="panel-section">
      <h3>Colour profile</h3>
      <div className="profile-control">
        <select
          value={clip.colorProfile}
          onChange={(e) => onSet(e.target.value as ColorProfile)}
          aria-label="Colour profile"
        >
          {PROFILES.map((p) => (
            <option key={p} value={p}>
              {PROFILE_LABEL[p]}
            </option>
          ))}
        </select>
        <span className={`muted profile-control__source--${clip.colorProfileSource}`}>
          {SOURCE_LABEL[clip.colorProfileSource] ?? clip.colorProfileSource}
        </span>
      </div>
    </section>
  );
}
