-- Agent editing (Phase 11, M8).
--
-- sequences / sequence_items (P11-T1): an ordered cut list. Every item is a range of one
-- clip (`t0`–`t1`, seconds on the clip's video timeline, like every other time in the
-- library; a whole clip is stored as 0–duration). `position` orders the items (the plan's
-- `order`, which is an SQL keyword). Written by `dailies_core::sequences` (the Sequences
-- page and the MCP tools); every change is one audit row, undoable once. Nothing here
-- touches media; deleting a sequence is not offered (undoing its creation while it is
-- empty is the only way one goes away, like collections, D61).
--
-- edit_outputs (P11-T2..T4): one row per export (FCPXML / OTIO / EDL), quick render or
-- Resolve hand-off, with its state, the file written and what was rehydrated, so the UI
-- and `get_output` can show progress and history. Paths are absolute (outputs live where
-- the user chose, outside the library).
--
-- edit_signals (P11-T5): cached per-clip editing signals (shot quality series, laughter /
-- applause events), keyed by clip and kind, recomputed when `version` changes. Derived
-- data: dropped and recomputed freely; not part of the restore comparison.

CREATE TABLE sequences (
    id          INTEGER PRIMARY KEY,
    title       TEXT NOT NULL,
    note        TEXT,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE sequence_items (
    id           INTEGER PRIMARY KEY,
    sequence_id  INTEGER NOT NULL REFERENCES sequences(id) ON DELETE CASCADE,
    clip_id      INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    t0           REAL NOT NULL CHECK (t0 >= 0),
    t1           REAL NOT NULL,
    position     INTEGER NOT NULL,
    note         TEXT,
    CHECK (t1 > t0)
);
CREATE INDEX sequence_items_order ON sequence_items(sequence_id, position);
CREATE INDEX sequence_items_clip ON sequence_items(clip_id);

CREATE TABLE edit_outputs (
    id           INTEGER PRIMARY KEY,
    sequence_id  INTEGER REFERENCES sequences(id) ON DELETE SET NULL,
    kind         TEXT NOT NULL CHECK (kind IN ('fcpxml', 'otio', 'edl', 'render', 'resolve')),
    state        TEXT NOT NULL CHECK (state IN ('running', 'done', 'failed')),
    path         TEXT,
    progress     REAL,
    detail_json  TEXT CHECK (detail_json IS NULL OR json_valid(detail_json)),
    error        TEXT,
    started_at   INTEGER NOT NULL,
    finished_at  INTEGER
);
CREATE INDEX edit_outputs_seq ON edit_outputs(sequence_id, id);

CREATE TABLE edit_signals (
    clip_id     INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    kind        TEXT NOT NULL,
    version     TEXT NOT NULL,
    json        TEXT NOT NULL CHECK (json_valid(json)),
    computed_at INTEGER NOT NULL,
    PRIMARY KEY (clip_id, kind)
) WITHOUT ROWID;
