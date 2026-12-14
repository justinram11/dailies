-- Dailies library schema v1 (P1-T3). Overview section 5.
-- Conventions: machine timestamps are INTEGER unix milliseconds (UTC); media times are REAL
-- seconds from clip start; enums are TEXT with CHECK constraints; JSON columns are TEXT
-- checked with json_valid; paths in clip_files are library-relative with forward slashes.
-- Every AI-derived row carries pipeline_version (model id + prompt hash).

CREATE TABLE cards (
    id            INTEGER PRIMARY KEY,
    volume_label  TEXT,
    serial        TEXT,
    first_seen    INTEGER NOT NULL
);

-- Split/chaptered recordings (P2-T8, deferred by D20).
CREATE TABLE takes (
    id          INTEGER PRIMARY KEY,
    created_at  INTEGER NOT NULL
);

CREATE TABLE clips (
    id                    INTEGER PRIMARY KEY,
    card_id               INTEGER REFERENCES cards(id),
    original_name         TEXT NOT NULL,
    source_profile        TEXT NOT NULL DEFAULT 'dji_pocket4p',   -- D14 SourceProfile id
    camera_make           TEXT,
    camera_model          TEXT,
    serial                TEXT,
    start_utc             INTEGER,                                -- unix ms
    tz_offset_min         INTEGER,
    time_source           TEXT NOT NULL DEFAULT 'unsynced_assumed'
                          CHECK (time_source IN ('synced', 'unsynced_assumed', 'user')),
    local_date            TEXT,                                   -- YYYY-MM-DD, fixed at ingest (P2-T5)
    duration_s            REAL,
    fps                   REAL,
    capture_fps           REAL,
    slowmo_factor         REAL,
    width                 INTEGER,
    height                INTEGER,
    codec                 TEXT,
    bit_depth             INTEGER,
    color_profile         TEXT NOT NULL DEFAULT 'unknown'
                          CHECK (color_profile IN ('dlog', 'dlog2', 'hlg', 'rec709', 'unknown')),
    color_profile_source  TEXT NOT NULL DEFAULT 'metadata'
                          CHECK (color_profile_source IN ('metadata', 'heuristic', 'user')),
    iso                   INTEGER,
    shutter               TEXT,
    wb                    INTEGER,
    lens                  TEXT,
    zoom                  REAL,
    audio_setup           TEXT NOT NULL DEFAULT 'unknown'
                          CHECK (audio_setup IN ('none', 'builtin', 'one_mic', 'two_mics', 'unknown')),
    take_id               INTEGER REFERENCES takes(id),
    rating                INTEGER CHECK (rating IS NULL OR rating BETWEEN 0 AND 5),
    pinned                INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    ingested_at           INTEGER NOT NULL
);
CREATE INDEX clips_start_utc ON clips(start_utc);
CREATE INDEX clips_local_date ON clips(local_date);
CREATE INDEX clips_take ON clips(take_id);

CREATE TABLE clip_files (
    id           INTEGER PRIMARY KEY,
    clip_id      INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    role         TEXT NOT NULL CHECK (role IN ('original', 'lrf', 'aac', 'thm', 'proxy', 'audio')),
    path         TEXT NOT NULL UNIQUE,
    size         INTEGER NOT NULL,
    mtime        INTEGER,
    xxh3         TEXT,
    md5          TEXT,
    local_state  TEXT NOT NULL DEFAULT 'present' CHECK (local_state IN ('present', 'evicted'))
);
CREATE INDEX clip_files_clip ON clip_files(clip_id);

-- Keyed by file, not clip. "Backed up" is derived (overview section 5).
CREATE TABLE backups (
    file_id      INTEGER NOT NULL REFERENCES clip_files(id) ON DELETE CASCADE,
    remote       TEXT NOT NULL,
    remote_path  TEXT NOT NULL,
    remote_md5   TEXT,
    verified_at  INTEGER,
    PRIMARY KEY (file_id, remote)
);

CREATE TABLE clip_raw_metadata (
    clip_id  INTEGER PRIMARY KEY REFERENCES clips(id) ON DELETE CASCADE,
    json     TEXT NOT NULL CHECK (json_valid(json))
);

-- Downsampled djmd track (P2-T7).
CREATE TABLE telemetry (
    clip_id      INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    t            REAL NOT NULL,
    iso          INTEGER,
    shutter      TEXT,
    wb           INTEGER,
    gimbal_quat  TEXT CHECK (gimbal_quat IS NULL OR json_valid(gimbal_quat)),
    PRIMARY KEY (clip_id, t)
) WITHOUT ROWID;

CREATE TABLE segments (
    id                INTEGER PRIMARY KEY,
    clip_id           INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    t0                REAL NOT NULL,
    t1                REAL NOT NULL,
    kind              TEXT NOT NULL CHECK (kind IN ('scene', 'shot')),
    caption           TEXT,
    tags_json         TEXT CHECK (tags_json IS NULL OR json_valid(tags_json)),
    keyframe_path     TEXT,
    pipeline_version  TEXT NOT NULL
);
CREATE INDEX segments_clip ON segments(clip_id, t0);

CREATE TABLE people (
    id           INTEGER PRIMARY KEY,
    name         TEXT,
    cover_face   INTEGER,     -- face_tracks.id (no FK: tracks are regenerated)
    is_operator  INTEGER NOT NULL DEFAULT 0 CHECK (is_operator IN (0, 1)),
    notes        TEXT,
    created_at   INTEGER NOT NULL
);

CREATE TABLE speaker_tracks (
    id                INTEGER PRIMARY KEY,
    clip_id           INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    local_label       TEXT NOT NULL,
    embedding         BLOB,
    person_id         INTEGER REFERENCES people(id) ON DELETE SET NULL,
    conf              REAL,
    pipeline_version  TEXT NOT NULL
);
CREATE INDEX speaker_tracks_clip ON speaker_tracks(clip_id);
CREATE INDEX speaker_tracks_person ON speaker_tracks(person_id);

CREATE TABLE transcript_words (
    id                INTEGER PRIMARY KEY,
    clip_id           INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    t0                REAL NOT NULL,
    t1                REAL NOT NULL,
    word              TEXT NOT NULL,
    speaker_track_id  INTEGER REFERENCES speaker_tracks(id) ON DELETE SET NULL,
    conf              REAL,
    pipeline_version  TEXT NOT NULL
);
CREATE INDEX transcript_words_clip ON transcript_words(clip_id, t0);

CREATE TABLE transcript_lines (
    id                INTEGER PRIMARY KEY,
    clip_id           INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    t0                REAL NOT NULL,
    t1                REAL NOT NULL,
    text              TEXT NOT NULL,
    speaker_track_id  INTEGER REFERENCES speaker_tracks(id) ON DELETE SET NULL,
    pipeline_version  TEXT NOT NULL
);
CREATE INDEX transcript_lines_clip ON transcript_lines(clip_id, t0);

CREATE TABLE face_tracks (
    id                INTEGER PRIMARY KEY,
    clip_id           INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    t0                REAL NOT NULL,
    t1                REAL NOT NULL,
    best_thumb        TEXT,
    embedding_mean    BLOB,
    person_id         INTEGER REFERENCES people(id) ON DELETE SET NULL,
    cluster_id        INTEGER,
    pipeline_version  TEXT NOT NULL
);
CREATE INDEX face_tracks_clip ON face_tracks(clip_id);
CREATE INDEX face_tracks_person ON face_tracks(person_id);
CREATE INDEX face_tracks_cluster ON face_tracks(cluster_id);

CREATE TABLE face_detections (
    id        INTEGER PRIMARY KEY,
    track_id  INTEGER NOT NULL REFERENCES face_tracks(id) ON DELETE CASCADE,
    t         REAL NOT NULL,
    bbox      TEXT NOT NULL CHECK (json_valid(bbox)),   -- [x, y, w, h] in proxy pixels
    quality   REAL
);
CREATE INDEX face_detections_track ON face_detections(track_id, t);

-- Confirmed exemplars; captured_at lets matching favour recent ones as children grow.
CREATE TABLE person_face_refs (
    person_id      INTEGER NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    face_track_id  INTEGER NOT NULL,
    embedding      BLOB,
    captured_at    INTEGER,
    PRIMARY KEY (person_id, face_track_id)
);
CREATE TABLE person_voice_refs (
    person_id         INTEGER NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    speaker_track_id  INTEGER NOT NULL,
    embedding         BLOB,
    captured_at       INTEGER,
    PRIMARY KEY (person_id, speaker_track_id)
);

CREATE TABLE events (
    id                INTEGER PRIMARY KEY,
    title             TEXT,
    summary           TEXT,
    t_start_utc       INTEGER NOT NULL,
    t_end_utc         INTEGER NOT NULL,
    pipeline_version  TEXT
);
CREATE TABLE event_clips (
    event_id  INTEGER NOT NULL REFERENCES events(id) ON DELETE CASCADE,
    clip_id   INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    PRIMARY KEY (event_id, clip_id)
);

CREATE TABLE days (
    date                TEXT PRIMARY KEY,        -- local date in the display zone (P2-T5)
    summary             TEXT,
    highlight_clip_ids  TEXT CHECK (highlight_clip_ids IS NULL OR json_valid(highlight_clip_ids)),
    pipeline_version    TEXT
);

CREATE TABLE tags (
    id    INTEGER PRIMARY KEY,
    name  TEXT NOT NULL UNIQUE COLLATE NOCASE
);
CREATE TABLE clip_tags (
    clip_id  INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    tag_id   INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    source   TEXT NOT NULL DEFAULT 'user' CHECK (source IN ('user', 'agent', 'auto')),
    PRIMARY KEY (clip_id, tag_id)
);

CREATE TABLE collections (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL,
    kind        TEXT NOT NULL DEFAULT 'manual' CHECK (kind IN ('manual', 'smart')),
    query_json  TEXT CHECK (query_json IS NULL OR json_valid(query_json)),
    created_at  INTEGER NOT NULL
);
CREATE TABLE collection_items (
    collection_id  INTEGER NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    clip_id        INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    position       INTEGER NOT NULL DEFAULT 0,
    t0             REAL,
    t1             REAL,
    PRIMARY KEY (collection_id, clip_id, position)
);

CREATE TABLE saved_searches (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL,
    query       TEXT NOT NULL,
    created_at  INTEGER NOT NULL
);

CREATE TABLE audit_log (
    id           INTEGER PRIMARY KEY,
    at           INTEGER NOT NULL,
    actor        TEXT NOT NULL CHECK (actor IN ('ui', 'mcp', 'system')),
    action       TEXT NOT NULL,
    before_json  TEXT CHECK (before_json IS NULL OR json_valid(before_json)),
    after_json   TEXT CHECK (after_json IS NULL OR json_valid(after_json))
);

-- Jobs are derived by the reconciler (P1-T4), one row per (clip, stage, pipeline_version).
CREATE TABLE jobs (
    id                INTEGER PRIMARY KEY,
    clip_id           INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    kind              TEXT NOT NULL,
    state             TEXT NOT NULL DEFAULT 'queued'
                      CHECK (state IN ('queued', 'running', 'done', 'failed')),
    priority          INTEGER NOT NULL DEFAULT 0,      -- higher runs first
    attempts          INTEGER NOT NULL DEFAULT 0,
    last_error        TEXT,
    not_before        INTEGER NOT NULL DEFAULT 0,      -- backoff gate, unix ms
    progress          REAL,
    created_at        INTEGER NOT NULL,
    started_at        INTEGER,
    finished_at       INTEGER,
    pipeline_version  TEXT NOT NULL,
    UNIQUE (clip_id, kind, pipeline_version)
);
CREATE INDEX jobs_runnable ON jobs(state, priority DESC, not_before, id);

-- The current output of each stage for each clip, and the version that produced it.
-- "Missing" = no row, or a row at another pipeline_version (P1-T4).
CREATE TABLE stage_outputs (
    clip_id           INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    stage             TEXT NOT NULL,
    pipeline_version  TEXT NOT NULL,
    produced_at       INTEGER NOT NULL,
    PRIMARY KEY (clip_id, stage)
) WITHOUT ROWID;

-- Full-text search (external-content FTS5, kept in sync by triggers).
CREATE VIRTUAL TABLE transcript_fts USING fts5(
    text, content='transcript_lines', content_rowid='id', tokenize='unicode61 remove_diacritics 2'
);
CREATE TRIGGER transcript_lines_ai AFTER INSERT ON transcript_lines BEGIN
    INSERT INTO transcript_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER transcript_lines_ad AFTER DELETE ON transcript_lines BEGIN
    INSERT INTO transcript_fts(transcript_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;
CREATE TRIGGER transcript_lines_au AFTER UPDATE OF text ON transcript_lines BEGIN
    INSERT INTO transcript_fts(transcript_fts, rowid, text) VALUES ('delete', old.id, old.text);
    INSERT INTO transcript_fts(rowid, text) VALUES (new.id, new.text);
END;

CREATE VIRTUAL TABLE segment_fts USING fts5(
    caption, tags_json, content='segments', content_rowid='id', tokenize='unicode61 remove_diacritics 2'
);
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

CREATE VIRTUAL TABLE people_fts USING fts5(
    name, notes, content='people', content_rowid='id', tokenize='unicode61 remove_diacritics 2'
);
CREATE TRIGGER people_ai AFTER INSERT ON people BEGIN
    INSERT INTO people_fts(rowid, name, notes) VALUES (new.id, new.name, new.notes);
END;
CREATE TRIGGER people_ad AFTER DELETE ON people BEGIN
    INSERT INTO people_fts(people_fts, rowid, name, notes) VALUES ('delete', old.id, old.name, old.notes);
END;
CREATE TRIGGER people_au AFTER UPDATE OF name, notes ON people BEGIN
    INSERT INTO people_fts(people_fts, rowid, name, notes) VALUES ('delete', old.id, old.name, old.notes);
    INSERT INTO people_fts(rowid, name, notes) VALUES (new.id, new.name, new.notes);
END;
