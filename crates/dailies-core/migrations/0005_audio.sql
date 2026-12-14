-- Phase 4 (M3): kept audio, transcripts, speakers.
--
-- audio_tracks: what the `audio` stage (P4-T1) found and kept for a clip. The file itself
--   is `audio/<clip_id>.flac` (16 kHz, s16), also a clip_files row with role 'audio'
--   (D17: the AI stages read it, never the original). `channels` = 2 only for two-mic
--   clips (each DJI Mic kept on its own channel); 0 = no audio at all (no file).
--   `time_scale` maps audio time onto video time: slow-motion audio comes from the
--   real-time .AAC sidecar, so its times are multiplied by the slow-mo factor. Every time
--   stored in transcript_*, speaker_turns is already in **video** time.
-- transcripts: one row per transcribed clip (P4-T2), also for clips where nothing was said,
--   so "transcribed, silent" and "not transcribed yet" can be told apart.
-- transcript_lines / transcript_words gain the mic channel (two-mic clips), a confidence
--   (mean word probability), a low-confidence flag and the detected language.
-- speaker_tracks gain the channel they were found on, their speaking time and the
--   embedding model; speaker_turns hold the diarization turns (P4-T3), which P6/P7 use for
--   moment-level person filters. `embedding` is little-endian f32, L2-normalised.

CREATE TABLE audio_tracks (
    clip_id           INTEGER PRIMARY KEY REFERENCES clips(id) ON DELETE CASCADE,
    source            TEXT NOT NULL CHECK (source IN ('mp4', 'aac', 'none')),
    setup             TEXT NOT NULL
                      CHECK (setup IN ('none', 'builtin', 'one_mic', 'two_mics', 'unknown')),
    channels          INTEGER NOT NULL CHECK (channels IN (0, 1, 2)),
    kept              TEXT NOT NULL CHECK (kept IN ('none', 'mix', 'left', 'right', 'both')),
    sample_rate       INTEGER NOT NULL,
    duration_s        REAL,                 -- real-time length of the kept audio
    time_scale        REAL NOT NULL DEFAULT 1,
    metrics_json      TEXT CHECK (metrics_json IS NULL OR json_valid(metrics_json)),
    pipeline_version  TEXT NOT NULL
);

CREATE TABLE transcripts (
    clip_id           INTEGER PRIMARY KEY REFERENCES clips(id) ON DELETE CASCADE,
    language          TEXT,                 -- most common detected language, NULL if silent
    speech_s          REAL NOT NULL,        -- audio seconds the VAD judged speech
    lines             INTEGER NOT NULL,
    words             INTEGER NOT NULL,
    dropped           INTEGER NOT NULL,     -- segments removed by the hallucination guards
    model             TEXT NOT NULL,
    transcribe_s      REAL,                 -- wall time (per machine, not compared on restore)
    pipeline_version  TEXT NOT NULL
);

ALTER TABLE transcript_lines ADD COLUMN channel INTEGER;
ALTER TABLE transcript_lines ADD COLUMN conf REAL;
ALTER TABLE transcript_lines ADD COLUMN low_conf INTEGER NOT NULL DEFAULT 0 CHECK (low_conf IN (0, 1));
ALTER TABLE transcript_lines ADD COLUMN lang TEXT;
ALTER TABLE transcript_words ADD COLUMN channel INTEGER;

ALTER TABLE speaker_tracks ADD COLUMN channel INTEGER;
ALTER TABLE speaker_tracks ADD COLUMN speech_s REAL;
ALTER TABLE speaker_tracks ADD COLUMN embedding_model TEXT;

CREATE TABLE speaker_turns (
    id                INTEGER PRIMARY KEY,
    clip_id           INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    speaker_track_id  INTEGER NOT NULL REFERENCES speaker_tracks(id) ON DELETE CASCADE,
    t0                REAL NOT NULL,
    t1                REAL NOT NULL,
    conf              REAL
);
CREATE INDEX speaker_turns_clip ON speaker_turns(clip_id, t0);
CREATE INDEX speaker_turns_track ON speaker_turns(speaker_track_id);
CREATE INDEX transcript_lines_speaker ON transcript_lines(speaker_track_id);
