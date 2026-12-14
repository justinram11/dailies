-- Phase 3 (M2): proxies and thumbnails.
--
-- proxies: what the `proxy` stage produced for a clip (P3-T1). The file itself is
--   `proxies/<clip_id>.mp4`, also catalogued as a clip_files row with role 'proxy' (so
--   restore can mark it present or missing). Backed up with the library (P9-T3).
-- thumbs: the layout of the poster + filmstrip sprite `thumbs/<clip_id>.webp` (P3-T2).
--   Not backed up: regenerated from the proxy after a restore (D12).
--   `frames_json` holds the proxy frame index of every tile (left to right, top to
--   bottom); the UI seeks to (index + 0.5) / fps so the browser shows exactly that frame
--   (the browser shows the frame with PTS <= t, ffmpeg the first at/after t: P0-T5).

CREATE TABLE proxies (
    clip_id           INTEGER PRIMARY KEY REFERENCES clips(id) ON DELETE CASCADE,
    codec             TEXT NOT NULL CHECK (codec IN ('hevc', 'h264')),
    width             INTEGER NOT NULL,
    height            INTEGER NOT NULL,
    fps               REAL NOT NULL,
    frames            INTEGER,
    duration_s        REAL,
    has_audio         INTEGER NOT NULL CHECK (has_audio IN (0, 1)),
    tonemapped        INTEGER NOT NULL CHECK (tonemapped IN (0, 1)),   -- HLG -> SDR Rec.709
    encoder           TEXT NOT NULL,                                   -- e.g. 'amf', 'amf-hybrid', 'software'
    encode_s          REAL,
    pipeline_version  TEXT NOT NULL
);

CREATE TABLE thumbs (
    clip_id           INTEGER PRIMARY KEY REFERENCES clips(id) ON DELETE CASCADE,
    tile_w            INTEGER NOT NULL,
    tile_h            INTEGER NOT NULL,
    cols              INTEGER NOT NULL,
    count             INTEGER NOT NULL,
    poster_index      INTEGER NOT NULL,
    fps               REAL NOT NULL,
    frames_json       TEXT NOT NULL CHECK (json_valid(frames_json)),
    look              TEXT NOT NULL,          -- 'standard' | 'vivid' | 'off' | 'none'
    lut_hash          TEXT,                   -- xxh3-128 of the .cube applied, NULL = none
    pipeline_version  TEXT NOT NULL
);
