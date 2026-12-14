-- Phase 9 M7 (P9-T4..T6): storage manager (eviction), rehydrate, backup status alerts.
--
-- 1. Eviction guard (D63): a card file can only go from 'present' to 'evicted' if a
--    verified backups row for it was re-checked against the remote in the last 120 s
--    (checked_at, written by verify::recheck / record_if_verified right after asking the
--    remote) and still carries the file's own MD5, size and path. Derived files (proxy,
--    kept audio) can never be evicted (D17). This holds for every writer, like the 0003
--    backup triggers: no code path can mark a local original as gone on the strength of
--    an old verified_at.
-- 2. storage_log: what the storage manager did (evict, rehydrate), per file, for the
--    dashboard and for the user's peace of mind. Rows are history only; nothing reads
--    them to decide anything.
-- 3. backup_alerts gains 'low_disk' (free space below the threshold, eviction off or
--    unable to free enough) and 'unbacked_48h' (a card file not verified in the backup
--    48 h after ingest). SQLite can't change a CHECK in place, so the table is rebuilt.

CREATE TRIGGER clip_files_evict_guard BEFORE UPDATE OF local_state ON clip_files
WHEN NEW.local_state = 'evicted' AND OLD.local_state = 'present' AND (
    NEW.role IN ('proxy', 'audio')
    OR NOT EXISTS (
        SELECT 1 FROM backups b
        WHERE b.file_id = NEW.id
          AND b.verified_at IS NOT NULL
          AND b.checked_at IS NOT NULL
          AND b.checked_at >= CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER) - 120000
          AND b.remote_md5 IS NEW.md5
          AND b.remote_size IS NEW.size
          AND b.remote_path IS NEW.path))
BEGIN
    SELECT RAISE(ABORT, 'clip_files: evicting needs a verified backup re-checked against the remote just now (and never a proxy or kept audio)');
END;

CREATE TABLE storage_log (
    id        INTEGER PRIMARY KEY,
    at        INTEGER NOT NULL,                 -- unix ms
    action    TEXT NOT NULL CHECK (action IN ('evict', 'rehydrate')),
    clip_id   INTEGER REFERENCES clips(id) ON DELETE SET NULL,
    file_id   INTEGER REFERENCES clip_files(id) ON DELETE SET NULL,
    path      TEXT NOT NULL,                    -- library-relative, as clip_files.path
    size      INTEGER NOT NULL,
    remote    TEXT,                             -- the remote the file was checked against
    detail    TEXT
);
CREATE INDEX storage_log_at ON storage_log(at);
CREATE INDEX storage_log_clip ON storage_log(clip_id);

CREATE TABLE backup_alerts_v10 (
    kind        TEXT PRIMARY KEY CHECK (kind IN ('token_invalid', 'quota_full', 'remote_unreachable',
                                                 'audit_mismatch', 'low_disk', 'unbacked_48h')),
    message     TEXT NOT NULL,
    first_at    INTEGER NOT NULL,
    last_at     INTEGER NOT NULL
);
INSERT INTO backup_alerts_v10 (kind, message, first_at, last_at)
    SELECT kind, message, first_at, last_at FROM backup_alerts;
DROP TABLE backup_alerts;
ALTER TABLE backup_alerts_v10 RENAME TO backup_alerts;

-- Eviction candidates: oldest first among originals.
CREATE INDEX IF NOT EXISTS clips_start ON clips(start_utc);
CREATE INDEX IF NOT EXISTS jobs_clip_state ON jobs(clip_id, state);
