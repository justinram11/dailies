-- Phase 9 M1 (P9-T1..T3, T7): Drive backup and restore.
--
-- 1. clip_files.local_state gains 'missing': known to the catalogue, but neither on this disk
--    nor (verified) in the backup. Restore (P9-T7) uses it for "not in Drive".
--    SQLite can't change a CHECK in place, so clip_files and backups are rebuilt together
--    (same pattern as 0002). backups gains remote_size, uploaded_at and checked_at.
-- 2. Safety triggers: a backups row can only carry verified_at if its remote_md5 and
--    remote_size equal the file's own md5 and size (computed from the card, P2-T2). This
--    holds for every writer, so no code path can mark a file backed up without a matching
--    remote hash. Changing a file's md5, size or path drops its backup rows.
-- 3. backup_attempts: the file-keyed retry state of the upload worker (jobs is clip-keyed
--    and loose files have no clip, D27/D30). backup_alerts: persistent alerts (token
--    invalid, quota full) for P9-T6. backup_state: small key/value state (last audit,
--    last snapshot). backup_blobs: library files the app generated and uploaded
--    (snapshots, config, sidecars) with their verified md5, for the manifest.

CREATE TABLE clip_files_v3 (
    id           INTEGER PRIMARY KEY,
    clip_id      INTEGER REFERENCES clips(id) ON DELETE CASCADE,
    card_id      INTEGER REFERENCES cards(id),
    role         TEXT NOT NULL
                 CHECK (role IN ('original', 'lrf', 'aac', 'thm', 'scr', 'other', 'proxy', 'audio')),
    name         TEXT,
    source_path  TEXT,
    path         TEXT NOT NULL UNIQUE,
    size         INTEGER NOT NULL,
    mtime        INTEGER,
    xxh3         TEXT,
    md5          TEXT,
    local_state  TEXT NOT NULL DEFAULT 'present'
                 CHECK (local_state IN ('present', 'evicted', 'missing')),
    ingested_at  INTEGER
);
INSERT INTO clip_files_v3 (id, clip_id, card_id, role, name, source_path, path, size, mtime,
                           xxh3, md5, local_state, ingested_at)
    SELECT id, clip_id, card_id, role, name, source_path, path, size, mtime,
           xxh3, md5, local_state, ingested_at FROM clip_files;

CREATE TABLE backups_v3 (
    file_id      INTEGER NOT NULL REFERENCES clip_files_v3(id) ON DELETE CASCADE,
    remote       TEXT NOT NULL,            -- rclone remote + base, e.g. 'dailies-gdrive:Dailies'
    remote_path  TEXT NOT NULL,            -- relative to the base, mirrors clip_files.path
    remote_md5   TEXT,                     -- what the remote reported, lowercase hex
    remote_size  INTEGER,
    uploaded_at  INTEGER,
    verified_at  INTEGER,                  -- set only through the trigger-checked path below
    checked_at   INTEGER,                  -- last time the remote was asked again (audit)
    PRIMARY KEY (file_id, remote)
);
-- Rows written before this migration had no size; they are dropped rather than trusted
-- (none exist: Phase 2 never wrote backups). The worker re-verifies and recreates them.
INSERT INTO backups_v3 (file_id, remote, remote_path, remote_md5, verified_at)
    SELECT file_id, remote, remote_path, remote_md5, NULL FROM backups;

DROP TABLE backups;
DROP TABLE clip_files;
ALTER TABLE clip_files_v3 RENAME TO clip_files;
ALTER TABLE backups_v3 RENAME TO backups;

CREATE INDEX clip_files_clip ON clip_files(clip_id);
CREATE INDEX clip_files_skip ON clip_files(name, size);
CREATE INDEX clip_files_hash ON clip_files(xxh3, size);

CREATE TRIGGER backups_verified_insert BEFORE INSERT ON backups
WHEN NEW.verified_at IS NOT NULL AND (
    NEW.remote_md5 IS NULL
    OR NEW.remote_size IS NULL
    OR NEW.remote_md5 IS NOT (SELECT md5 FROM clip_files WHERE id = NEW.file_id)
    OR NEW.remote_size IS NOT (SELECT size FROM clip_files WHERE id = NEW.file_id)
    OR NEW.remote_path IS NOT (SELECT path FROM clip_files WHERE id = NEW.file_id))
BEGIN
    SELECT RAISE(ABORT, 'backups: verified_at needs remote_md5/remote_size/remote_path equal to the file''s');
END;

CREATE TRIGGER backups_verified_update BEFORE UPDATE ON backups
WHEN NEW.verified_at IS NOT NULL AND (
    NEW.remote_md5 IS NULL
    OR NEW.remote_size IS NULL
    OR NEW.remote_md5 IS NOT (SELECT md5 FROM clip_files WHERE id = NEW.file_id)
    OR NEW.remote_size IS NOT (SELECT size FROM clip_files WHERE id = NEW.file_id)
    OR NEW.remote_path IS NOT (SELECT path FROM clip_files WHERE id = NEW.file_id))
BEGIN
    SELECT RAISE(ABORT, 'backups: verified_at needs remote_md5/remote_size/remote_path equal to the file''s');
END;

CREATE TRIGGER clip_files_identity_changed AFTER UPDATE OF md5, size, path ON clip_files
WHEN OLD.md5 IS NOT NEW.md5 OR OLD.size IS NOT NEW.size OR OLD.path IS NOT NEW.path
BEGIN
    DELETE FROM backups WHERE file_id = NEW.id;
END;

CREATE TABLE backup_attempts (
    file_id     INTEGER NOT NULL REFERENCES clip_files(id) ON DELETE CASCADE,
    remote      TEXT NOT NULL,
    attempts    INTEGER NOT NULL DEFAULT 0,
    last_error  TEXT,
    not_before  INTEGER NOT NULL DEFAULT 0,   -- backoff gate, unix ms
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (file_id, remote)
);

CREATE TABLE backup_alerts (
    kind        TEXT PRIMARY KEY CHECK (kind IN ('token_invalid', 'quota_full', 'remote_unreachable', 'audit_mismatch')),
    message     TEXT NOT NULL,
    first_at    INTEGER NOT NULL,
    last_at     INTEGER NOT NULL
);

CREATE TABLE backup_state (
    key    TEXT PRIMARY KEY,
    value  TEXT NOT NULL
);

CREATE TABLE backup_blobs (
    remote       TEXT NOT NULL,
    remote_path  TEXT NOT NULL,
    kind         TEXT NOT NULL CHECK (kind IN ('db_snapshot', 'vec_snapshot', 'config', 'lut', 'sidecar', 'manifest')),
    md5          TEXT NOT NULL,
    size         INTEGER NOT NULL,
    uploaded_at  INTEGER NOT NULL,
    PRIMARY KEY (remote, remote_path)
);
