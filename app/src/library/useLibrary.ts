// The library's clip list, kept fresh: a full reload after an import or restore, a single
// clip refresh when its proxy or thumbnails finish.
import { useCallback, useEffect, useState } from "react";
import { api, type LibraryClip } from "../api";

const REFRESH_KINDS = ["proxy", "thumbs", "transcribe"];

export function useLibrary() {
  const [clips, setClips] = useState<LibraryClip[] | null>(null);
  const [error, setError] = useState<string | null>(null);

  const reload = useCallback(async () => {
    try {
      setClips(await api.libraryClips());
      setError(null);
    } catch (e) {
      setError(String(e));
    }
  }, []);

  const refreshClip = useCallback(async (id: number) => {
    const c = await api.libraryClip(id).catch(() => null);
    if (!c) return;
    setClips((list) => (list ? list.map((x) => (x.id === id ? c : x)) : list));
  }, []);

  useEffect(() => {
    void (async () => {
      await reload();
    })();
    // Stages whose output the grid shows (playable proxy, sprite, has-speech).
    const subs = [
      api.onJobEvent((ev) => {
        if (ev.state === "done" && REFRESH_KINDS.includes(ev.kind)) {
          void refreshClip(ev.clipId);
        }
      }),
      api.onIngestEvent((ev) => {
        if (ev.type === "finished" || ev.type === "ready") void reload();
      }),
    ];
    return () => {
      for (const s of subs) void s.then((f) => f());
    };
  }, [reload, refreshClip]);

  return { clips, error, reload, refreshClip };
}
