-- P10-T4 performance pass: indexes for lookups that scanned whole tables on a year of
-- footage (EXPLAIN QUERY PLAN in crates/dailies-service/tests/perf_db.rs).
--
-- stage_outputs by stage: "clips with a stage done" (the grid's speech flag), the
--   Settings → Processing table, the storage manager's required-outputs check.
-- jobs by kind: reprocess bookkeeping (pending jobs of a stage, stale jobs of a stage).
-- clip_files by card: card cleanup (P10-T6) and "files of this card".
-- ingests by card: the last folder/drive a card was imported from.
CREATE INDEX IF NOT EXISTS stage_outputs_stage ON stage_outputs(stage, pipeline_version);
CREATE INDEX IF NOT EXISTS jobs_kind_state ON jobs(kind, state);
CREATE INDEX IF NOT EXISTS clip_files_card ON clip_files(card_id, role);
CREATE INDEX IF NOT EXISTS ingests_card ON ingests(card_id);
