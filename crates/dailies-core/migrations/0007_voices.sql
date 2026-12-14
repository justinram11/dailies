-- P4-T4 (M5): cross-clip voice clusters and voice → person links.
--
-- voice_clusters: global clusters of speaker tracks by voice embedding (one embedding model
--   per cluster: tracks are only compared within a model). `centroid` is the L2-normalised,
--   speech-weighted mean of the members' embeddings (little-endian f32). Ids are
--   AUTOINCREMENT and kept across a full re-cluster where the members mostly stay
--   together, so a UI can hold on to them. `person_id` is derived: the person most of the
--   cluster's speech is assigned to (NULL if none), never set from outside.
-- speaker_tracks gain their cluster (`voice_cluster_id`, `cluster_sim` = cosine to the
--   centroid when assigned), the person link's confidence and where it came from
--   (`person_conf`, `person_source`: 'voice' = matched against the person's voice refs
--   above the assign threshold) and the speech level in dBFS (`level_db`, from the
--   `diarize` stage; a near, loud voice on the built-in mic is a hint for the operator).
--   A re-run of `diarize` re-creates a clip's tracks, so everything here is re-derived
--   from person_voice_refs (which keep their own copy of the embedding), not kept by id.
-- voice_candidates: the best people for each track (rank 1..3) with score and evidence,
--   also below the threshold: the "is this Priya?" question P6 shows. `assigned` = 1 for
--   the one that became speaker_tracks.person_id.
-- person_voice_refs is rebuilt (nothing wrote it before M5): confirmed voice exemplars of
--   a person, positive or negative ("not this person"), each with its embedding, model,
--   where it was heard (clip, track at the time, t0/t1 to play a sample), the capture
--   time (matching favours refs captured near the track, so a child's changing voice
--   extends the person), and the audit_log action that added it (undo deletes by it).
-- voice_state: per embedding model, when the last full re-cluster ran and on how many
--   tracks (the stage re-clusters everything when the track count has grown enough).
-- audit_log gains `undone_at` / `undone_by` so an action is undone once.

CREATE TABLE voice_clusters (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    embedding_model  TEXT NOT NULL,
    centroid         BLOB NOT NULL,
    tracks           INTEGER NOT NULL DEFAULT 0,
    clips            INTEGER NOT NULL DEFAULT 0,
    speech_s         REAL NOT NULL DEFAULT 0,
    first_utc        INTEGER,
    last_utc         INTEGER,
    person_id        INTEGER REFERENCES people(id) ON DELETE SET NULL,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);
CREATE INDEX voice_clusters_model ON voice_clusters(embedding_model);
CREATE INDEX voice_clusters_person ON voice_clusters(person_id);

ALTER TABLE speaker_tracks ADD COLUMN voice_cluster_id INTEGER REFERENCES voice_clusters(id) ON DELETE SET NULL;
ALTER TABLE speaker_tracks ADD COLUMN cluster_sim REAL;
ALTER TABLE speaker_tracks ADD COLUMN person_conf REAL;
ALTER TABLE speaker_tracks ADD COLUMN person_source TEXT;   -- 'voice' (P4-T4); P6 adds its own
ALTER TABLE speaker_tracks ADD COLUMN level_db REAL;
CREATE INDEX speaker_tracks_cluster ON speaker_tracks(voice_cluster_id);

DROP TABLE person_voice_refs;
CREATE TABLE person_voice_refs (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    person_id         INTEGER NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    kind              TEXT NOT NULL DEFAULT 'positive' CHECK (kind IN ('positive', 'negative')),
    source            TEXT NOT NULL CHECK (source IN ('cluster', 'track', 'enrol')),
    embedding         BLOB NOT NULL,
    embedding_model   TEXT NOT NULL,
    speech_s          REAL,
    clip_id           INTEGER REFERENCES clips(id) ON DELETE SET NULL,
    speaker_track_id  INTEGER,          -- the track at the time (no FK: tracks are re-made)
    t0                REAL,             -- a stretch of that clip with the voice (video time)
    t1                REAL,
    captured_at       INTEGER,          -- the clip's capture time, unix ms
    audit_id          INTEGER REFERENCES audit_log(id) ON DELETE SET NULL,
    created_at        INTEGER NOT NULL
);
CREATE INDEX person_voice_refs_person ON person_voice_refs(person_id);
CREATE INDEX person_voice_refs_model ON person_voice_refs(embedding_model);
CREATE INDEX person_voice_refs_audit ON person_voice_refs(audit_id);

CREATE TABLE voice_candidates (
    speaker_track_id  INTEGER NOT NULL REFERENCES speaker_tracks(id) ON DELETE CASCADE,
    person_id         INTEGER NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    rank              INTEGER NOT NULL,
    score             REAL NOT NULL,
    assigned          INTEGER NOT NULL DEFAULT 0 CHECK (assigned IN (0, 1)),
    evidence_json     TEXT CHECK (evidence_json IS NULL OR json_valid(evidence_json)),
    PRIMARY KEY (speaker_track_id, person_id)
);
CREATE INDEX voice_candidates_person ON voice_candidates(person_id, score);

CREATE TABLE voice_state (
    embedding_model   TEXT PRIMARY KEY,
    full_at           INTEGER,
    full_tracks       INTEGER NOT NULL DEFAULT 0
);

ALTER TABLE audit_log ADD COLUMN undone_at INTEGER;
ALTER TABLE audit_log ADD COLUMN undone_by INTEGER;
