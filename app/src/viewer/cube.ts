// .cube (Resolve/Adobe 3D LUT) parsing, with a cache per URL. Data order in the file is R
// fastest, then G, then B: exactly the x/y/z order of a WebGL 3D texture, so the parsed
// array uploads as is.

export interface Cube {
  size: number;
  /** size³ RGB triplets, R fastest. */
  data: Float32Array;
  title: string | null;
}

export function parseCube(text: string): Cube {
  let size = 0;
  let title: string | null = null;
  let data: Float32Array | null = null;
  let n = 0;
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim();
    if (!line || line.startsWith("#")) continue;
    const c = line.charCodeAt(0);
    const isNum = (c >= 48 && c <= 57) || c === 45 || c === 46 || c === 43;
    if (!isNum) {
      if (line.startsWith("LUT_3D_SIZE")) {
        size = parseInt(line.slice(11), 10);
        data = new Float32Array(size * size * size * 3);
      } else if (line.startsWith("TITLE")) {
        title = line.slice(5).trim().replace(/^"|"$/g, "");
      } else if (line.startsWith("LUT_1D_SIZE")) {
        throw new Error("1D LUTs are not supported");
      }
      continue;
    }
    if (!data) throw new Error("LUT data before LUT_3D_SIZE");
    const parts = line.split(/\s+/);
    if (parts.length < 3) throw new Error(`bad LUT row: ${line}`);
    data[n++] = Number(parts[0]);
    data[n++] = Number(parts[1]);
    data[n++] = Number(parts[2]);
  }
  if (!data || n !== data.length) {
    throw new Error(`LUT has ${n / 3} entries, expected ${size ** 3}`);
  }
  return { size, data, title };
}

const cache = new Map<string, Promise<Cube>>();

/** Fetch and parse a LUT once per URL (the media URL, which includes the file name). */
export function loadCube(url: string): Promise<Cube> {
  let p = cache.get(url);
  if (!p) {
    p = fetch(url)
      .then((r) => {
        if (!r.ok) throw new Error(`LUT fetch failed: ${r.status}`);
        return r.text();
      })
      .then(parseCube);
    p.catch(() => cache.delete(url));
    cache.set(url, p);
  }
  return p;
}
