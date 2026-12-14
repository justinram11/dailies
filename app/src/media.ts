// Media access (base URL + per-run token, D24) and looks, shared by every view.
import { createContext, useContext } from "react";
import type { LibraryClip, LooksView, MediaAccess } from "./api";

export interface MediaCtx {
  access: MediaAccess | null;
  looks: LooksView | null;
  /** Thumbnail sprite URL for a clip (overridable by the self-test). */
  spriteFor: (clip: LibraryClip) => string | null;
}

export const MediaContext = createContext<MediaCtx>({
  access: null,
  looks: null,
  spriteFor: () => null,
});

export function useMedia(): MediaCtx {
  return useContext(MediaContext);
}
