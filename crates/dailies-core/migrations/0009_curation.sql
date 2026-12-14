-- Curation (P8-T3, M6): the user's tags, ratings and collections, written by the clip
-- detail panel and the MCP write tools (`dailies_core::curation`), every change audited.
-- The tables exist since 0001 (tags, clip_tags, collections, collection_items, clips.rating);
-- this adds the indexes the "clips with this tag / in this collection" lookups and search
-- filters (`tag:`, `rating:`) need, and an audit index for "recent changes by actor".

CREATE INDEX IF NOT EXISTS clip_tags_tag ON clip_tags(tag_id);
CREATE INDEX IF NOT EXISTS collection_items_clip ON collection_items(clip_id);
CREATE INDEX IF NOT EXISTS collection_items_order ON collection_items(collection_id, position);
CREATE INDEX IF NOT EXISTS audit_log_actor ON audit_log(actor, id);
