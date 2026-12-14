-- Phase 5 (M4): scenes, keyframes, captions, transcript chunks, events and day summaries.
--
-- segments is rebuilt with AUTOINCREMENT ids: vectors in vectors.sqlite use the segment
-- id as their rowid, and that file is snapshotted on its own (weekly, P9-T3), so an id
-- must never be handed to a different segment after a re-segmentation or a restore. Rows
-- written before this migration (none in practice: nothing wrote segments before M4) are
-- carried over.
--
-- One segment row per scene of a clip (P5-T1, the `segment` stage):
--   kind      'shot' = a whole shot between hard cuts; 'scene' = a sub-scene of a longer
--             shot, cut at a content change or at the maximum length (`boundary` says
--             which: 'start' | 'cut' | 'change' | 'max').
--   f0, f1    proxy frame indices [f0, f1); t0/t1 are seconds on the video timeline.
--   keyframes_json  (P5-T2, `keyframes` stage) [{frame, t, path, sharpness}], path relative
--             to the library root (frames/<clip>/…, purgeable: re-rendered from the frame
--             index when missing); keyframe_path = the first one.
--   caption, tags_json, caption_json, notable, people_count (P5-T3, `caption` stage): the
--             VLM's structured output (caption_json holds every field) and the version
--             that wrote it (caption_version: model + prompt hash, D10).
-- transcript_chunks (P5-T4, `embed` stage): ~30 s windows of transcript lines, the unit
--   of transcript_chunk vectors (rowid = chunk id, AUTOINCREMENT for the same reason).
-- events / days (P5-T5, `day` stage): local_date ties an event to its day; input_hash
--   lets a rebuild keep an event (and its LLM title/summary) whose inputs didn't change.

DROP TRIGGER IF EXISTS segments_ai;
DROP TRIGGER IF EXISTS segments_ad;
DROP TRIGGER IF EXISTS segments_au;
DROP TABLE IF EXISTS segment_fts;

ALTER TABLE segments RENAME TO segments_old;
DROP INDEX IF EXISTS segments_clip;

CREATE TABLE segments (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    clip_id           INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    idx               INTEGER NOT NULL DEFAULT 0,
    t0                REAL NOT NULL,
    t1                REAL NOT NULL,
    f0                INTEGER,
    f1                INTEGER,
    kind              TEXT NOT NULL CHECK (kind IN ('scene', 'shot')),
    boundary          TEXT,
    caption           TEXT,
    tags_json         TEXT CHECK (tags_json IS NULL OR json_valid(tags_json)),
    caption_json      TEXT CHECK (caption_json IS NULL OR json_valid(caption_json)),
    notable           INTEGER CHECK (notable IS NULL OR notable IN (0, 1)),
    people_count      INTEGER,
    caption_version   TEXT,
    keyframe_path     TEXT,
    keyframes_json    TEXT CHECK (keyframes_json IS NULL OR json_valid(keyframes_json)),
    keyframes_version TEXT,
    pipeline_version  TEXT NOT NULL
);
INSERT INTO segments (id, clip_id, t0, t1, kind, caption, tags_json, keyframe_path, pipeline_version)
    SELECT id, clip_id, t0, t1, kind, caption, tags_json, keyframe_path, pipeline_version FROM segments_old;
DROP TABLE segments_old;
CREATE INDEX segments_clip ON segments(clip_id, t0);
CREATE INDEX segments_notable ON segments(notable) WHERE notable = 1;

CREATE VIRTUAL TABLE segment_fts USING fts5(
    caption, tags_json, content='segments', content_rowid='id', tokenize='unicode61 remove_diacritics 2'
);
INSERT INTO segment_fts(segment_fts) VALUES ('rebuild');
CREATE TRIGGER segments_ai AFTER INSERT ON segments BEGIN
    INSERT INTO segment_fts(rowid, caption, tags_json) VALUES (new.id, new.caption, new.tags_json);
END;
CREATE TRIGGER segments_ad AFTER DELETE ON segments BEGIN
    INSERT INTO segment_fts(segment_fts, rowid, caption, tags_json)
        VALUES ('delete', old.id, old.caption, old.tags_json);
END;
CREATE TRIGGER segments_au AFTER UPDATE OF caption, tags_json ON segments BEGIN
    INSERT INTO segment_fts(segment_fts, rowid, caption, tags_json)
        VALUES ('delete', old.id, old.caption, old.tags_json);
    INSERT INTO segment_fts(rowid, caption, tags_json) VALUES (new.id, new.caption, new.tags_json);
END;

CREATE TABLE transcript_chunks (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    clip_id           INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    t0                REAL NOT NULL,
    t1                REAL NOT NULL,
    text              TEXT NOT NULL,
    pipeline_version  TEXT NOT NULL
);
CREATE INDEX transcript_chunks_clip ON transcript_chunks(clip_id, t0);

ALTER TABLE events ADD COLUMN local_date TEXT;
ALTER TABLE events ADD COLUMN input_hash TEXT;
CREATE INDEX events_date ON events(local_date, t_start_utc);
CREATE INDEX event_clips_clip ON event_clips(clip_id);

ALTER TABLE days ADD COLUMN highlights_json TEXT CHECK (highlights_json IS NULL OR json_valid(highlights_json));
ALTER TABLE days ADD COLUMN input_hash TEXT;
ALTER TABLE days ADD COLUMN updated_at INTEGER;
