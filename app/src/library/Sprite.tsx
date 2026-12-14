// One tile of a clip's thumbnail sprite (P3-T2): poster or a filmstrip frame. The sprite is
// a single WebP per clip, so moving between frames never touches the network or disk.
import type { CSSProperties } from "react";
import type { ThumbInfo } from "../api";
import "./Sprite.css";

interface Props {
  url: string | null;
  thumbs: ThumbInfo | null;
  /** Tile index; defaults to the poster. */
  index?: number;
  className?: string;
}

export function Sprite({ url, thumbs, index, className }: Props) {
  if (!url || !thumbs) {
    return <div className={`sprite sprite--empty ${className ?? ""}`} />;
  }
  const i = Math.max(0, Math.min(index ?? thumbs.posterIndex, thumbs.count - 1));
  const cols = thumbs.cols;
  const rows = Math.ceil(thumbs.count / cols);
  const col = i % cols;
  const row = Math.floor(i / cols);
  const portrait = thumbs.tileH > thumbs.tileW;
  // Dynamic values travel as custom properties; the rules live in Sprite.css.
  const vars = {
    "--sprite-url": `url("${url}")`,
    "--sprite-size": `${cols * 100}% ${rows * 100}%`,
    "--sprite-pos": `${cols > 1 ? (col / (cols - 1)) * 100 : 0}% ${rows > 1 ? (row / (rows - 1)) * 100 : 0}%`,
    "--sprite-aspect": `${thumbs.tileW} / ${thumbs.tileH}`,
  } as CSSProperties;
  return (
    <div className={`sprite-frame ${className ?? ""}`}>
      <div className={`sprite${portrait ? " sprite--portrait" : ""}`} style={vars} />
    </div>
  );
}
