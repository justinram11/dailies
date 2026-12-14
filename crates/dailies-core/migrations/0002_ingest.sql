-- Phase 2 (ingest and metadata).
--
-- 1. clip_files: clip_id becomes nullable (unclassified DCIM files and orphan sidecars are
--    copied, verified and backed up like everything else, but belong to no clip); new roles
--    'scr' (MISC/THM screen-nail) and 'other' (anything the source profile doesn't know);
--    `name` + `card_id` + `source_path` for the cheap skip and provenance.
--    SQLite can't relax NOT NULL in place, so the table is rebuilt. `backups` references it
--    and is rebuilt alongside, so no backup row is cascaded away by the DROP.
-- 2. cards: per-card display-zone override and "shift all times" correction (P2-T5).
-- 3. clips: raw color tag, time check flag, the raw container time.
-- 4. ingests: one row per ingest run (progress, resumability, notifications).

CREATE TABLE clip_files_v2 (
    id           INTEGER PRIMARY KEY,
    clip_id      INTEGER REFERENCES clips(id) ON DELETE CASCADE,
    card_id      INTEGER REFERENCES cards(id),
    role         TEXT NOT NULL
                 CHECK (role IN ('original', 'lrf', 'aac', 'thm', 'scr', 'other', 'proxy', 'audio')),
    name         TEXT,                 -- file name on the card (cheap skip key with size, mtime)
    source_path  TEXT,                 -- path relative to the card root at ingest, '/'-separated
    path         TEXT NOT NULL UNIQUE, -- library-relative, '/'-separated
    size         INTEGER NOT NULL,
    mtime        INTEGER,              -- unix ms, preserved from the card
    xxh3         TEXT,
    md5          TEXT,
    local_state  TEXT NOT NULL DEFAULT 'present' CHECK (local_state IN ('present', 'evicted')),
    ingested_at  INTEGER
);
INSERT INTO clip_files_v2 (id, clip_id, role, path, size, mtime, xxh3, md5, local_state)
    SELECT id, clip_id, role, path, size, mtime, xxh3, md5, local_state FROM clip_files;

CREATE TABLE backups_v2 (
    file_id      INTEGER NOT NULL REFERENCES clip_files_v2(id) ON DELETE CASCADE,
    remote       TEXT NOT NULL,
    remote_path  TEXT NOT NULL,
    remote_md5   TEXT,
    verified_at  INTEGER,
    PRIMARY KEY (file_id, remote)
);
INSERT INTO backups_v2 SELECT file_id, remote, remote_path, remote_md5, verified_at FROM backups;

DROP TABLE backups;
DROP TABLE clip_files;
ALTER TABLE clip_files_v2 RENAME TO clip_files;   -- also rewrites backups_v2's reference
ALTER TABLE backups_v2 RENAME TO backups;

CREATE INDEX clip_files_clip ON clip_files(clip_id);
CREATE INDEX clip_files_skip ON clip_files(name, size);
CREATE INDEX clip_files_hash ON clip_files(xxh3, size);

-- Display zone override for travel: an IANA name ('Asia/Kolkata') or a fixed offset
-- ('+05:30'). NULL = the configured import zone.
ALTER TABLE cards ADD COLUMN tz_override TEXT;
-- "Shift all times" correction for the card, in ms; clips then get time_source = 'user'.
ALTER TABLE cards ADD COLUMN time_shift_ms INTEGER NOT NULL DEFAULT 0;
-- Set when clips on the card disagree about clock sync (P2-T5).
ALTER TABLE cards ADD COLUMN mixed_sync INTEGER NOT NULL DEFAULT 0;
ALTER TABLE cards ADD COLUMN camera_serial TEXT;
CREATE UNIQUE INDEX cards_identity ON cards(serial, volume_label);

-- The DJI ColorGammaSxS value as written by the camera (also for unknown values).
ALTER TABLE clips ADD COLUMN color_profile_raw TEXT;
-- NULL = fine; 'check' = ambiguous sync, show a "check time" badge; 'unexpected' = the
-- filename/creation_time delta fits no rule.
ALTER TABLE clips ADD COLUMN time_flag TEXT
    CHECK (time_flag IS NULL OR time_flag IN ('check', 'unexpected'));
-- creation_time exactly as the container states it (unix ms, read as UTC).
ALTER TABLE clips ADD COLUMN creation_time_raw INTEGER;
-- Camera-zone timestamp from the file name (unix ms of the naive value read as UTC).
ALTER TABLE clips ADD COLUMN filename_time_raw INTEGER;

CREATE TABLE ingests (
    id             INTEGER PRIMARY KEY,
    card_id        INTEGER REFERENCES cards(id),
    source_root    TEXT NOT NULL,
    state          TEXT NOT NULL DEFAULT 'running'
                   CHECK (state IN ('running', 'done', 'failed', 'paused_space', 'interrupted')),
    started_at     INTEGER NOT NULL,
    finished_at    INTEGER,
    files_total    INTEGER NOT NULL DEFAULT 0,
    bytes_total    INTEGER NOT NULL DEFAULT 0,
    files_copied   INTEGER NOT NULL DEFAULT 0,
    files_skipped  INTEGER NOT NULL DEFAULT 0,
    files_dup      INTEGER NOT NULL DEFAULT 0,
    clips_new      INTEGER NOT NULL DEFAULT 0,
    message        TEXT
);
