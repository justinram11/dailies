-- Full-range sources in proxies (D96, found in P13-T0).
--
-- The proxy recipe (D24) tagged every proxy limited range (`setparams=range=tv`) without
-- converting full-range sources (`color_range = pc`, `yuvj*`: Canon MP4, iPhone and other
-- phone videos imported since P11-T6), which stretched their levels (36-228 -> 20-250).
-- DJI video is limited range and was right. The recipe now converts (`scale=...:
-- out_range=tv`) and records the source's range; proxies made before carry NULL.
--
-- Clips whose original video stream is full range (from the ffprobe dump kept at ingest,
-- ignoring cover-art streams) get their colour-dependent stage outputs dropped, the same
-- set a colour-profile override drops (proxy, thumbs, keyframes, faces, people), so the
-- reconciler redoes them; the proxy stage re-encodes because their `source_range` is NULL.
-- Every other existing proxy is recorded as 'tv' and kept.

ALTER TABLE proxies ADD COLUMN source_range TEXT CHECK (source_range IN ('tv', 'pc'));

CREATE TEMP TABLE full_range_clips AS
SELECT DISTINCT m.clip_id AS clip_id
FROM clip_raw_metadata m, json_each(m.json, '$.ffprobe.streams') s
WHERE json_valid(m.json)
  AND json_extract(s.value, '$.codec_type') = 'video'
  AND COALESCE(json_extract(s.value, '$.disposition.attached_pic'), 0) != 1
  AND (json_extract(s.value, '$.color_range') = 'pc'
       OR json_extract(s.value, '$.pix_fmt') LIKE 'yuvj%');

UPDATE proxies SET source_range = 'tv'
WHERE clip_id NOT IN (SELECT clip_id FROM full_range_clips);

DELETE FROM stage_outputs
WHERE clip_id IN (SELECT clip_id FROM full_range_clips)
  AND stage IN ('proxy', 'thumbs', 'keyframes', 'faces', 'people');

DELETE FROM jobs
WHERE clip_id IN (SELECT clip_id FROM full_range_clips)
  AND kind IN ('proxy', 'thumbs', 'keyframes', 'faces', 'people')
  AND state != 'running';

DROP TABLE full_range_clips;
