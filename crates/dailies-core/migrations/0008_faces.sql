-- Phase 6 (M5): faces, face clusters, face → person links, face–voice evidence.
--
-- Nothing wrote the face tables of 0001, so they are rebuilt.
--
-- face_tracks: one face followed through a clip (the `faces` stage, P6-T1), from proxy
--   frames sampled at `faces.sample_fps` with the AI LUT applied. `max_w` is the widest
--   detection in proxy pixels; `small` = never wider than `faces.min_face_px`, so it is
--   tracked but not embedded, clustered or named. `embedding_mean` is the quality-weighted
--   mean ArcFace embedding (L2-normalised little-endian f32) of the detections that were
--   embedded. `quality` 0..1 from size, sharpness, pose and occluded eyes (sunglasses).
--   `suspect` = 'static' (no landmark or texture change at all: a photo, a poster) or
--   'screen' (inside a detected rectangle: a TV, a phone, a picture frame); a suspect
--   track is never named automatically. `motion` and `mouth` are the track's median
--   texture change and mean mouth activity between samples. `ignored` = "not a person".
--   `best_*` is the detection the cover crop comes from; `best_thumb` its file under
--   frames/ (purgeable, re-rendered from the proxy). Ids are AUTOINCREMENT: exemplars keep
--   a track id after the track is re-made.
-- face_tracks.cluster_id / cluster_sim, person_id / person_conf / person_source are set by
--   the `people` stage and the People actions: person_source 'face' (matched against the
--   person's face exemplars), 'face_cluster' (most of its cluster is that person and it
--   scores as a candidate), 'face_voice' (a candidate whose lips move with that person's
--   assigned voice). Like voices (D54), links are always derived from exemplars.
-- face_detections: every sampled detection of a track ([x, y, w, h] and 5 landmarks in
--   proxy pixels, detector score, quality, mouth activity since the previous sample).
-- face_clusters: global clusters per embedding model (AUTOINCREMENT ids kept across a full
--   re-cluster by member overlap). `person_id` is derived (who most members are);
--   `ignored` (not a person: every member is ignored, also future ones) and `hidden`
--   (a stranger the user doesn't want to see) are user flags.
-- person_face_refs (rebuilt): confirmed face exemplars, positive or negative, each with its
--   own embedding, quality, where it was seen and when (capture time: matching favours
--   exemplars captured near the track, so children growing up extend the person), and
--   the audit_log action that added it.
-- face_candidates: the best ≤ 3 people per track with score and evidence, also below the
--   threshold.
-- face_state: per embedding model, the last full re-cluster.
-- face_voice_evidence: per clip, a face track and a speaker track that look like the same
--   person: 'mic' (close-miked voice while only that face is filmed), 'lips' (its mouth
--   moves while that voice speaks and not otherwise), 'cooccur' (the only face while the
--   only non-operator voice speaks; weak).
-- link_rejections: face/voice cluster pairs the user said are not the same person.

DROP TABLE face_detections;
DROP TABLE person_face_refs;
DROP TABLE face_tracks;

CREATE TABLE face_clusters (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    embedding_model  TEXT NOT NULL,
    centroid         BLOB NOT NULL,
    tracks           INTEGER NOT NULL DEFAULT 0,
    clips            INTEGER NOT NULL DEFAULT 0,
    seen_s           REAL NOT NULL DEFAULT 0,
    first_utc        INTEGER,
    last_utc         INTEGER,
    cover_track      INTEGER,          -- best member track (no FK: tracks are re-made)
    person_id        INTEGER REFERENCES people(id) ON DELETE SET NULL,
    ignored          INTEGER NOT NULL DEFAULT 0 CHECK (ignored IN (0, 1)),
    hidden           INTEGER NOT NULL DEFAULT 0 CHECK (hidden IN (0, 1)),
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);
CREATE INDEX face_clusters_model ON face_clusters(embedding_model);
CREATE INDEX face_clusters_person ON face_clusters(person_id);

CREATE TABLE face_tracks (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    clip_id           INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    t0                REAL NOT NULL,
    t1                REAL NOT NULL,
    detections        INTEGER NOT NULL DEFAULT 0,
    embedded          INTEGER NOT NULL DEFAULT 0,
    max_w             REAL NOT NULL DEFAULT 0,
    quality           REAL NOT NULL DEFAULT 0,
    small             INTEGER NOT NULL DEFAULT 0 CHECK (small IN (0, 1)),
    suspect           TEXT CHECK (suspect IS NULL OR suspect IN ('static', 'screen')),
    motion            REAL,
    mouth             REAL,
    best_t            REAL,
    best_frame        INTEGER,
    best_bbox         TEXT CHECK (best_bbox IS NULL OR json_valid(best_bbox)),
    best_thumb        TEXT,
    embedding_mean    BLOB,
    embedding_model   TEXT,
    ignored           INTEGER NOT NULL DEFAULT 0 CHECK (ignored IN (0, 1)),
    cluster_id        INTEGER REFERENCES face_clusters(id) ON DELETE SET NULL,
    cluster_sim       REAL,
    person_id         INTEGER REFERENCES people(id) ON DELETE SET NULL,
    person_conf       REAL,
    person_source     TEXT,
    pipeline_version  TEXT NOT NULL
);
CREATE INDEX face_tracks_clip ON face_tracks(clip_id, t0);
CREATE INDEX face_tracks_person ON face_tracks(person_id);
CREATE INDEX face_tracks_cluster ON face_tracks(cluster_id);

CREATE TABLE face_detections (
    id        INTEGER PRIMARY KEY,
    track_id  INTEGER NOT NULL REFERENCES face_tracks(id) ON DELETE CASCADE,
    t         REAL NOT NULL,
    frame     INTEGER NOT NULL,
    bbox      TEXT NOT NULL CHECK (json_valid(bbox)),   -- [x, y, w, h] in proxy pixels
    kps       TEXT CHECK (kps IS NULL OR json_valid(kps)),
    score     REAL,
    quality   REAL,
    mouth     REAL
);
CREATE INDEX face_detections_track ON face_detections(track_id, t);

CREATE TABLE person_face_refs (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    person_id        INTEGER NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    kind             TEXT NOT NULL DEFAULT 'positive' CHECK (kind IN ('positive', 'negative')),
    source           TEXT NOT NULL CHECK (source IN ('cluster', 'track')),
    embedding        BLOB NOT NULL,
    embedding_model  TEXT NOT NULL,
    quality          REAL,
    clip_id          INTEGER REFERENCES clips(id) ON DELETE SET NULL,
    face_track_id    INTEGER,          -- the track at the time (no FK: tracks are re-made)
    t                REAL,
    captured_at      INTEGER,          -- the clip's capture time, unix ms
    audit_id         INTEGER REFERENCES audit_log(id) ON DELETE SET NULL,
    created_at       INTEGER NOT NULL
);
CREATE INDEX person_face_refs_person ON person_face_refs(person_id);
CREATE INDEX person_face_refs_audit ON person_face_refs(audit_id);

CREATE TABLE face_candidates (
    face_track_id  INTEGER NOT NULL REFERENCES face_tracks(id) ON DELETE CASCADE,
    person_id      INTEGER NOT NULL REFERENCES people(id) ON DELETE CASCADE,
    rank           INTEGER NOT NULL,
    score          REAL NOT NULL,
    assigned       INTEGER NOT NULL DEFAULT 0 CHECK (assigned IN (0, 1)),
    evidence_json  TEXT CHECK (evidence_json IS NULL OR json_valid(evidence_json)),
    PRIMARY KEY (face_track_id, person_id)
);
CREATE INDEX face_candidates_person ON face_candidates(person_id, score);

CREATE TABLE face_state (
    embedding_model  TEXT PRIMARY KEY,
    full_at          INTEGER,
    full_tracks      INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE face_voice_evidence (
    face_track_id     INTEGER NOT NULL REFERENCES face_tracks(id) ON DELETE CASCADE,
    speaker_track_id  INTEGER NOT NULL REFERENCES speaker_tracks(id) ON DELETE CASCADE,
    clip_id           INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    kind              TEXT NOT NULL CHECK (kind IN ('mic', 'lips', 'cooccur')),
    score             REAL NOT NULL,
    overlap_s         REAL NOT NULL,
    detail_json       TEXT CHECK (detail_json IS NULL OR json_valid(detail_json)),
    PRIMARY KEY (face_track_id, speaker_track_id)
);
CREATE INDEX face_voice_evidence_clip ON face_voice_evidence(clip_id);

CREATE TABLE link_rejections (
    face_cluster_id   INTEGER NOT NULL,
    voice_cluster_id  INTEGER NOT NULL,
    audit_id          INTEGER REFERENCES audit_log(id) ON DELETE SET NULL,
    created_at        INTEGER NOT NULL,
    PRIMARY KEY (face_cluster_id, voice_cluster_id)
);
