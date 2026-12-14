// Getting a finished export onto the phone. "Save to Photos" is the share sheet with the
// file attached (iOS offers Save Video there); the file has to be in memory first, and the
// share call has to come straight from a tap, so the sheet downloads it before showing the
// button. Very large files skip that and only offer Download (Files app).

/** Above this the file is not loaded into memory for sharing (T0 measures iOS's limit). */
export const SHARE_MAX_BYTES = 1_500_000_000;

export function canShareFiles(): boolean {
  try {
    const probe = new File([new Uint8Array(1)], "probe.mp4", { type: "video/mp4" });
    return typeof navigator.share === "function" && !!navigator.canShare?.({ files: [probe] });
  } catch {
    return false;
  }
}

/** Download `url` into a File, reporting progress (0–1). */
export async function fetchFile(
  url: string,
  name: string,
  onProgress: (p: number) => void,
  signal?: AbortSignal,
): Promise<File> {
  const r = await fetch(url, { credentials: "same-origin", signal });
  if (!r.ok) throw new Error(r.status === 410 ? "The export was deleted." : `${r.status}`);
  const total = Number(r.headers.get("content-length") ?? 0);
  const parts: BlobPart[] = [];
  let got = 0;
  const reader = r.body?.getReader();
  if (!reader) return new File([await r.blob()], name, { type: "video/mp4" });
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    parts.push(value);
    got += value.byteLength;
    if (total) onProgress(got / total);
  }
  return new File(parts, name, { type: "video/mp4" });
}

/** Opens the share sheet; false if the user dismissed it. */
export async function shareFile(file: File): Promise<boolean> {
  try {
    await navigator.share({ files: [file] });
    return true;
  } catch (e) {
    if (e instanceof DOMException && e.name === "AbortError") return false;
    throw e;
  }
}
