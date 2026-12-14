-- Clip delete (D78): "Recently deleted" (soft delete) and deleting a clip's footage from
-- this computer (hard delete, a tombstone stays).
--
-- clips.deleted_at / deleted_state: NULL while the clip is in the library. 'trash' = in
-- Recently deleted: every file is kept, nothing derived is touched, the clip is only
-- hidden (grid, search, days, people, MCP) and restorable as it was. 'purged' = its local
-- files are gone (original, sidecars, proxy, thumbnails, kept audio, frames/face crops)
-- and its derived rows deleted; the clips row plus its card-file rows (name, size, mtime,
-- xxh3, MD5, path) and their backups rows stay as a tombstone: it lets "Restore from
-- backup" download the original again (the card files are 'evicted' when their backup
-- was re-checked at delete time, else 'missing'), and makes a re-import of the same card
-- or phone export skip the clip instead of silently adding it back.
--
-- clips_purged_guard: a purged clip can only become live again once its original is on
-- disk (restore from backup or "import anyway" put it back first).
--
-- storage_log gains 'delete' (a local file removed by a hard delete) and 'restore'
-- (a hard-deleted clip's file brought back); SQLite can't change a CHECK in place, so the
-- table is rebuilt.

ALTER TABLE clips ADD COLUMN deleted_at INTEGER;
ALTER TABLE clips ADD COLUMN deleted_state TEXT
    CHECK (deleted_state IS NULL OR deleted_state IN ('trash', 'purged'));
CREATE INDEX clips_deleted ON clips(deleted_at) WHERE deleted_at IS NOT NULL;

CREATE TRIGGER clips_purged_guard BEFORE UPDATE OF deleted_state ON clips
WHEN OLD.deleted_state = 'purged' AND NEW.deleted_state IS NOT 'purged' AND NOT EXISTS (
    SELECT 1 FROM clip_files f
    WHERE f.clip_id = NEW.id AND f.role = 'original' AND f.local_state = 'present')
BEGIN
    SELECT RAISE(ABORT, 'clips: a clip whose footage was deleted comes back only with its original on disk');
END;

CREATE TABLE storage_log_v13 (
    id        INTEGER PRIMARY KEY,
    at        INTEGER NOT NULL,                 -- unix ms
    action    TEXT NOT NULL CHECK (action IN ('evict', 'rehydrate', 'delete', 'restore')),
    clip_id   INTEGER REFERENCES clips(id) ON DELETE SET NULL,
    file_id   INTEGER REFERENCES clip_files(id) ON DELETE SET NULL,
    path      TEXT NOT NULL,                    -- library-relative, as clip_files.path
    size      INTEGER NOT NULL,
    remote    TEXT,                             -- the remote the file was checked against
    detail    TEXT
);
INSERT INTO storage_log_v13 (id, at, action, clip_id, file_id, path, size, remote, detail)
    SELECT id, at, action, clip_id, file_id, path, size, remote, detail FROM storage_log;
DROP TABLE storage_log;
ALTER TABLE storage_log_v13 RENAME TO storage_log;
CREATE INDEX storage_log_at ON storage_log(at);
CREATE INDEX storage_log_clip ON storage_log(clip_id);
