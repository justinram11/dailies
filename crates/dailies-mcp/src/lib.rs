//! The Dailies MCP server (Phase 8): read tools and resources over the library, served by
//! the core service on streamable HTTP (`/mcp`, behind the bearer token) and reachable from
//! stdio-only clients through `dailies-mcp-stdio`.
//!
//! M3 shipped the transport and the read tools (P8-T1/T2, all `readOnlyHint`); M6 adds the
//! guarded write tools (P8-T3, `write`: no read-only hint, identity-changing ones flagged
//! `destructiveHint`, every change an `audit_log` row with actor `mcp`, undoable with the
//! `undo` tool; nothing deletes media and "forget this person" is not offered) and the
//! agent-ergonomics pass (P8-T4: descriptions with examples, `next_steps` hints).
//!
//! Output conventions: compact JSON text, `snake_case` keys, stable integer ids
//! (`clip_id`, `event_id`, `person_id`), clip-relative times as seconds (`t0`, `t1`) plus
//! `timecode` (`HH:MM:SS.mmm`), wall-clock times as local ISO 8601 with the clip's offset
//! (`at`), lists paginated with `limit` / `offset` / `total` / `next_offset`.

pub mod changes;
mod edit;
mod fmt;
mod frames;
mod hints;
mod read;
mod resources;
mod write;

use std::path::PathBuf;
use std::sync::Arc;

use dailies_core::{Db, Library};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, ListResourceTemplatesResult, ListResourcesResult,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, ServerCapabilities,
    ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

pub use read::ToolError;

pub use dailies_core::mcp_client::MCP_PATH;

/// What the tools read: the library's DB and files, and the config dir (backup remote,
/// looks and sidecar paths are read from the config at call time, so changes in the app
/// apply without a restart).
#[derive(Clone)]
pub struct McpContext {
    pub db: Db,
    pub library: Library,
    pub config_dir: PathBuf,
    /// The service's search engine (keyword + vectors; MCP never asks for the rewrite).
    pub engine: dailies_search::Engine,
    /// The People facade the People page uses (naming, merging, undo; P8-T3).
    pub people: dailies_ai::faces::people::SharedPeople,
    /// The job scheduler, so a colour profile change re-queues the colour-dependent stages.
    pub scheduler: dailies_jobs::Scheduler,
    /// Exports, renders and the Resolve hand-off (Phase 11), with the backup's rehydrate.
    pub editor: dailies_edit::Editor,
}

impl McpContext {
    fn config(&self) -> dailies_core::Config {
        dailies_core::Config::load_or_init(&self.config_dir).unwrap_or_default()
    }
}

/// The MCP server: one instance per request (stateless HTTP), cheap to create.
#[derive(Clone)]
pub struct DailiesMcp {
    ctx: Arc<McpContext>,
    #[allow(dead_code)] // used by the `tool_handler` expansion
    tool_router: ToolRouter<Self>,
}

const INSTRUCTIONS: &str = "Dailies is the user's local library of camera footage (DJI Osmo Pocket 4 Pro). \
Clips are grouped by local day and into events (e.g. 'Walk by the river') with day summaries; every scene has a caption from a local vision model, speech is transcribed and split by speaker, and faces and voices are grouped into people the user has named. \
To answer 'what did I do on <day> and who was there': get_day({\"date\": \"last saturday\"}) (relative dates work) gives the summary, events, people with the clips and times they appear, and every clip; then get_event / get_clip / get_transcript / get_frames to dig in. \
To find something: search({\"query\": \"kids at the beach\"}) (spoken words, what a scene shows, plus filters like dates, `slow-mo`, `two mics`, `with:Nora`, `tag:beach`). \
Ids are stable (`clip_id`, `event_id`, `person_id`, `collection_id`, `audit_id`); times are seconds from clip start (`t0`, `t1`) plus `timecode` HH:MM:SS.mmm and wall-clock `at` (local ISO 8601). Lists are paginated: pass `next_offset` back as `offset`. Results carry `next_steps` hints. \
Write tools (tag_clip, untag_clip, set_rating, collections, sequences, set_person_name, merge_people, set_color_profile) change only the catalogue, never media; each returns an `audit_id` that undo({\"audit_id\": N}) reverts, and list_changes shows what you changed. Ask the user before renaming or merging people, changing a colour profile or sending a sequence to DaVinci Resolve. \
To make a video: find moments (search, get_day, find_sound_moments), clean the ranges (suggest_cut_points; get_edit_signals for blur/shake/exposure, pauses between words, near duplicates), create_sequence + add_to_sequence in story order, then export_sequence (fcpxml / otio / edl for an editor, referencing the original camera files), render_sequence (a finished MP4 with optional crossfades, music and captions) or send_to_resolve (a new DaVinci Resolve project). Exports and renders write new files only; they never change or delete footage.";

// ---- tool arguments ----

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct SearchFilters {
    /// First local date to include, `YYYY-MM-DD`.
    pub date_from: Option<String>,
    /// Last local date to include, `YYYY-MM-DD`.
    pub date_to: Option<String>,
    /// User tags the clip must carry (all of them), e.g. `["beach"]`.
    pub tags: Vec<String>,
    /// Only clips rated at least this many stars (1-5).
    pub min_rating: Option<i64>,
    /// Only clips in this collection (`collection_id` from `list_collections`).
    pub collection_id: Option<i64>,
    /// Colour profiles (any of): `dlog`, `dlog2`, `hlg`, `rec709`, `unknown`.
    pub profiles: Vec<String>,
    /// `true` = slow-motion clips only, `false` = normal speed only.
    pub slowmo: Option<bool>,
    /// `true` = clips where someone speaks, `false` = transcribed and silent.
    pub speech: Option<bool>,
    /// Microphone setups (any of): `none`, `builtin`, `one_mic`, `two_mics`.
    pub audio_setups: Vec<String>,
    /// Transcript language code, e.g. `en`, `zh`.
    pub lang: Option<String>,
    /// Person ids (from `list_people`); moments where each of them is seen or heard.
    pub people: Vec<i64>,
    pub min_duration_s: Option<f64>,
    pub max_duration_s: Option<f64>,
    /// Substring of the clip file name, e.g. `0017`.
    pub file: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchArgs {
    /// What to look for, in plain words. Spoken words are matched in transcripts; filters
    /// written in the text are understood too: dates (`yesterday`, `last weekend`,
    /// `in March`, `2026-11-24`, `since Nov 20`), `slow-mo`, `two mics`, `one mic`,
    /// `no speech`, `dlog`, `hlg`, `longer than 30s`, `file:0017`, `"exact phrase"`,
    /// `-exclude`. An empty query with filters lists matching clips.
    pub query: String,
    /// Structured filters, combined with those found in `query`.
    #[serde(default)]
    pub filters: Option<SearchFilters>,
    /// Moments per page (default 10, max 50).
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: Option<u32>,
    /// `relevance` (default), `newest` or `oldest`.
    #[serde(default)]
    pub sort: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListDaysArgs {
    /// First local date, `YYYY-MM-DD` (inclusive).
    #[serde(default)]
    pub from: Option<String>,
    /// Last local date, `YYYY-MM-DD` (inclusive).
    #[serde(default)]
    pub to: Option<String>,
    /// Days per page, newest first (default 30, max 366).
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DayArgs {
    /// Local date `YYYY-MM-DD` (from `list_days` or a search result's `date`), or a single
    /// relative day: `today`, `yesterday`, `last saturday`, `saturday`, `Nov 22`.
    pub date: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct IdArgs {
    /// The id (`event_id` for get_event, `person_id` for get_person).
    pub id: i64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ClipArgs {
    /// `clip_id` from `search`, `get_day` or `list_clips`.
    pub clip_id: i64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TranscriptArgs {
    pub clip_id: i64,
    /// Only lines ending after this many seconds from clip start.
    #[serde(default)]
    pub t0: Option<f64>,
    /// Only lines starting before this many seconds from clip start.
    #[serde(default)]
    pub t1: Option<f64>,
    /// Also return word-level times (bigger output).
    #[serde(default)]
    pub words: bool,
    /// Lines per page (default 200, max 1000).
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListClipsArgs {
    /// First local date, `YYYY-MM-DD`.
    #[serde(default)]
    pub from: Option<String>,
    /// Last local date, `YYYY-MM-DD`.
    #[serde(default)]
    pub to: Option<String>,
    /// Clips per page, newest first (default 50, max 500).
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FramesArgs {
    pub clip_id: i64,
    /// Seconds from clip start (1 to 6 of them), e.g. a search result's `t0`.
    pub times: Vec<f64>,
    /// Image width in pixels (default 768, 160 to 1280).
    #[serde(default)]
    pub width: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SetPersonNameArgs {
    /// `person_id` from `list_people`, `get_day` or `get_clip`.
    pub person_id: i64,
    /// The new name, e.g. `Nora`.
    pub name: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MergePeopleArgs {
    /// The person who stays (keeps their id and name).
    pub keep_person_id: i64,
    /// The person folded into `keep_person_id` (their faces and voices move over; this id
    /// goes away until the merge is undone).
    pub merge_person_id: i64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ClipsTagsArgs {
    /// Clips to change (1 to 500 `clip_id`s).
    pub clip_ids: Vec<i64>,
    /// Tag names, e.g. `["beach", "kids"]`; matched ignoring case, created as needed.
    pub tags: Vec<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RatingArgs {
    /// Clips to rate (1 to 500 `clip_id`s).
    pub clip_ids: Vec<i64>,
    /// Stars 0-5; `null` clears the rating.
    #[serde(default)]
    pub rating: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CollectionArgs {
    /// `collection_id` from `list_collections` or `create_collection`.
    pub collection_id: i64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CreateCollectionArgs {
    /// Name of the new collection, e.g. `Beach day selects`.
    pub name: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CollectionItemArg {
    pub clip_id: i64,
    /// Optional range start, seconds from clip start (give `t1` too).
    #[serde(default)]
    pub t0: Option<f64>,
    /// Optional range end, seconds from clip start.
    #[serde(default)]
    pub t1: Option<f64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AddToCollectionArgs {
    pub collection_id: i64,
    /// Clips or clip ranges to append, in order, e.g.
    /// `[{"clip_id": 12}, {"clip_id": 14, "t0": 3.5, "t1": 9.0}]`.
    pub items: Vec<CollectionItemArg>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RemoveFromCollectionArgs {
    pub collection_id: i64,
    /// Clips to take out (every range of each).
    pub clip_ids: Vec<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SetColorProfileArgs {
    /// Clips to change (1 to 500 `clip_id`s).
    pub clip_ids: Vec<i64>,
    /// `dlog`, `dlog2`, `hlg`, `rec709` or `unknown`.
    pub profile: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListChangesArgs {
    /// Whose changes: `mcp` (default: yours), `ui`, `system` or `all`.
    #[serde(default)]
    pub actor: Option<String>,
    /// Changes per page, newest first (default 20, max 200).
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UndoArgs {
    /// The `audit_id` a write tool returned (or one from `list_changes`).
    pub audit_id: i64,
}

fn ok_json(v: serde_json::Value) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::success(vec![ContentBlock::text(
        serde_json::to_string(&v).unwrap_or_default(),
    )]))
}

/// A read tool's result with its `next_steps` hints (P8-T4).
fn read_result(
    tool: &str,
    r: Result<serde_json::Value, ToolError>,
) -> Result<CallToolResult, ErrorData> {
    tool_result(r.map(|mut v| {
        hints::add(tool, &mut v);
        v
    }))
}

/// Tool-level failures go back to the agent as an error result it can read and act on;
/// only unexpected failures are logged.
fn tool_result(r: Result<serde_json::Value, ToolError>) -> Result<CallToolResult, ErrorData> {
    match r {
        Ok(v) => ok_json(v),
        Err(e) => {
            if let ToolError::Internal(err) = &e {
                tracing::warn!(target: "dailies::mcp", error = %format!("{err:#}"), "tool failed");
            }
            Ok(CallToolResult::error(vec![ContentBlock::text(
                e.to_string(),
            )]))
        }
    }
}

#[tool_router]
impl DailiesMcp {
    pub fn new(ctx: McpContext) -> Self {
        Self {
            ctx: Arc::new(ctx),
            tool_router: Self::tool_router(),
        }
    }

    // ---- read tools ----

    #[tool(
        description = "Search the footage by what was said (transcripts), what is visible (scene captions and images) and who is there, with filters. Returns moments best first: clip_id, t0/t1 (seconds from clip start), timecode (HH:MM:SS.mmm), at (local wall-clock time), why (said / seen / caption), transcript `text` and scene `caption` with **hits**, speakers, people; plus `read_as` (how the query was understood) and paging (`next_offset`). Filters can be written in the query (`yesterday`, `last weekend`, `in March`, `slow-mo`, `two mics`, `dlog`, `with:Nora`, `tag:beach`, `rating:4`, `longer than 30s`, `file:0017`, `\"exact phrase\"`, `-exclude`) or passed in `filters`. Examples: {\"query\": \"kids on the beach last saturday\"}; {\"query\": \"microphone\", \"limit\": 5}; {\"query\": \"\", \"filters\": {\"people\": [3], \"date_from\": \"2026-11-21\", \"date_to\": \"2026-11-21\"}} lists the moments person 3 is seen or heard that day.",
        annotations(
            title = "Search footage",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn search(
        &self,
        Parameters(a): Parameters<SearchArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        read_result("search", read::search(&self.ctx, a).await)
    }

    #[tool(
        description = "List shooting days, newest first, with `today` (the user's local date and weekday, for resolving 'last Saturday'). Per day: date, weekday, clips, footage seconds, first/last clip time, clips with speech, slow-motion clips, colour profiles, whether a day summary exists. Paginated. Example: {\"from\": \"2026-11-01\", \"to\": \"2026-11-30\"}.",
        annotations(title = "List days", read_only_hint = true, open_world_hint = false)
    )]
    async fn list_days(
        &self,
        Parameters(a): Parameters<ListDaysArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        read_result("list_days", read::list_days(&self.ctx, a).await)
    }

    #[tool(
        description = "One day in detail - the tool for 'what did I do on <day> and who was there?'. Returns the day summary, events (event_id, title, summary, start/end), highlights (clip_id + t0 + caption), people (person_id, name, seen/heard, and per clip the time ranges they appear: clip_id, t0, t1, timecode, at) and every clip in time order (clip_id, local start time, duration, profile, mic setup, speech, first spoken line). `date` is YYYY-MM-DD or a relative day. Examples: {\"date\": \"2026-11-21\"}; {\"date\": \"last saturday\"}; {\"date\": \"yesterday\"}.",
        annotations(title = "Get day", read_only_hint = true, open_world_hint = false)
    )]
    async fn get_day(
        &self,
        Parameters(a): Parameters<DayArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        read_result("get_day", read::get_day(&self.ctx, &a.date).await)
    }

    #[tool(
        description = "An event (clips that belong together, e.g. 'Afternoon at the beach', grouped automatically by time and scene) with its title, summary, start/end, the people seen or heard in it (with clip_id and time ranges) and its clips. Event ids come from get_day. Example: {\"id\": 4}.",
        annotations(title = "Get event", read_only_hint = true, open_world_hint = false)
    )]
    async fn get_event(
        &self,
        Parameters(a): Parameters<IdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        read_result("get_event", read::get_event(&self.ctx, a.id).await)
    }

    #[tool(
        description = "List clips, newest first, optionally within a date range: clip_id, file name, date, local start time, duration, profile, slow motion, speech. Paginated. Use `search` to find clips by content. Example: {\"from\": \"2026-11-21\", \"to\": \"2026-11-21\", \"limit\": 100}.",
        annotations(title = "List clips", read_only_hint = true, open_world_hint = false)
    )]
    async fn list_clips(
        &self,
        Parameters(a): Parameters<ListClipsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        read_result("list_clips", read::list_clips(&self.ctx, a).await)
    }

    #[tool(
        description = "Everything about one clip: camera metadata (start time and its source, duration, fps, slow-motion factor, resolution, codec, ISO/shutter/WB), colour profile and where it came from, mic setup, the user's rating, tags and collections, transcript summary, speakers, people (seen/heard with time ranges), scenes (t0/t1, timecode, caption, tags, notable), processing state, backup and storage state of each file with absolute paths. Example: {\"clip_id\": 12}.",
        annotations(title = "Get clip", read_only_hint = true, open_world_hint = false)
    )]
    async fn get_clip(
        &self,
        Parameters(a): Parameters<ClipArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        read_result("get_clip", read::get_clip(&self.ctx, a.clip_id).await)
    }

    #[tool(
        description = "A clip's transcript as timed, speaker-attributed lines (t0/t1 seconds from clip start, timecode, speaker (the person's name once named, else \"Speaker N\"), text; `low_conf` marks unsure lines), optionally only between t0 and t1 seconds and with word times. Paginated. Example: {\"clip_id\": 12, \"t0\": 30, \"t1\": 90}.",
        annotations(
            title = "Get transcript",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_transcript(
        &self,
        Parameters(a): Parameters<TranscriptArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        read_result("get_transcript", read::get_transcript(&self.ctx, a).await)
    }

    #[tool(
        description = "People the user has named (faces and voices grouped across clips): person_id, name, clips they appear in, seen/heard counts, first and last date. When nobody is named yet the list is empty with a note saying how many face and voice groups wait for a name in the People page. No arguments.",
        annotations(title = "List people", read_only_hint = true, open_world_hint = false)
    )]
    async fn list_people(&self) -> Result<CallToolResult, ErrorData> {
        read_result("list_people", read::list_people(&self.ctx).await)
    }

    #[tool(
        description = "One person: their days (date + clip count), who they appear with (person_id, name, shared clips) and their newest appearances (clip_id, at, seen/heard, time ranges with timecodes). Example: {\"id\": 3}.",
        annotations(title = "Get person", read_only_hint = true, open_world_hint = false)
    )]
    async fn get_person(
        &self,
        Parameters(a): Parameters<IdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        read_result("get_person", read::get_person(&self.ctx, a.id).await)
    }

    #[tool(
        description = "Look at a clip: JPEG stills at the given times (seconds from clip start), colour-corrected to Rec.709 like the app shows them. Decoded from the local proxy, so it works even when the original is only in the backup. Up to 6 times per call. Example: {\"clip_id\": 12, \"times\": [8.9, 15.0]}.",
        annotations(title = "Get frames", read_only_hint = true, open_world_hint = false)
    )]
    async fn get_frames(
        &self,
        Parameters(a): Parameters<FramesArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        match frames::get_frames(&self.ctx, a).await {
            Ok(content) => Ok(CallToolResult::success(content)),
            Err(e) => tool_result(Err(e)),
        }
    }

    #[tool(
        description = "Library totals: today's date, clips, days, date range, hours of footage, storage by kind, originals present/evicted, transcription coverage, processing backlog by stage, backup coverage. No arguments.",
        annotations(
            title = "Library stats",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn library_stats(&self) -> Result<CallToolResult, ErrorData> {
        read_result("library_stats", read::library_stats(&self.ctx).await)
    }

    #[tool(
        description = "The user's tags with how many clips carry each, most used first. No arguments.",
        annotations(title = "List tags", read_only_hint = true, open_world_hint = false)
    )]
    async fn list_tags(&self) -> Result<CallToolResult, ErrorData> {
        tool_result(write::list_tags(&self.ctx).await)
    }

    #[tool(
        description = "The user's collections (hand-picked lists of clips or clip ranges): collection_id, name, number of items. No arguments.",
        annotations(
            title = "List collections",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_collections(&self) -> Result<CallToolResult, ErrorData> {
        tool_result(write::list_collections(&self.ctx).await)
    }

    #[tool(
        description = "One collection's items in order: clip_id, clip name, date, at, and the t0/t1 range with timecode when the item is part of a clip. Example: {\"collection_id\": 2}.",
        annotations(
            title = "Get collection",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_collection(
        &self,
        Parameters(a): Parameters<CollectionArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(write::get_collection(&self.ctx, a).await)
    }

    #[tool(
        description = "Your recent changes (newest first): audit_id, when, action, a one-line summary, whether it is undone and whether you can undo it. `actor` mcp (default, your own), ui, system or all. Paginated. Example: {} or {\"actor\": \"all\", \"limit\": 50}.",
        annotations(title = "List changes", read_only_hint = true, open_world_hint = false)
    )]
    async fn list_changes(
        &self,
        Parameters(a): Parameters<ListChangesArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(write::list_changes(&self.ctx, a).await)
    }

    // ---- write tools (P8-T3): no read-only hint; identity-changing ones are destructive ----

    #[tool(
        description = "Add tags to clips (the user's own labels, shown in the app and usable as search filters `tag:beach`). Tags are created as needed and matched ignoring case; a clip already carrying a tag is left as is. Returns an audit_id for undo. Example: {\"clip_ids\": [12, 14], \"tags\": [\"beach\", \"kids\"]}.",
        annotations(
            title = "Tag clips",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn tag_clip(
        &self,
        Parameters(a): Parameters<ClipsTagsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(write::tag_clip(&self.ctx, a).await)
    }

    #[tool(
        description = "Remove tags from clips (the clips themselves are untouched). Returns an audit_id for undo. Example: {\"clip_ids\": [12], \"tags\": [\"beach\"]}.",
        annotations(
            title = "Untag clips",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn untag_clip(
        &self,
        Parameters(a): Parameters<ClipsTagsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(write::untag_clip(&self.ctx, a).await)
    }

    #[tool(
        description = "Set clips' star rating (0-5) or clear it with null. Search with `rating:4` or filters.min_rating finds rated clips. Returns an audit_id for undo. Example: {\"clip_ids\": [12], \"rating\": 5}.",
        annotations(
            title = "Rate clips",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn set_rating(
        &self,
        Parameters(a): Parameters<RatingArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(write::set_rating(&self.ctx, a).await)
    }

    #[tool(
        description = "Create an empty manual collection (a hand-picked list of clips, e.g. selects for an edit) and return its collection_id; then add_to_collection. Returns an audit_id for undo. Example: {\"name\": \"Beach day selects\"}.",
        annotations(
            title = "Create collection",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn create_collection(
        &self,
        Parameters(a): Parameters<CreateCollectionArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(write::create_collection(&self.ctx, a).await)
    }

    #[tool(
        description = "Append clips, or ranges of clips (t0/t1 seconds, e.g. a search moment), to a collection in the given order; an identical item already there is skipped. Returns an audit_id for undo. Example: {\"collection_id\": 2, \"items\": [{\"clip_id\": 12}, {\"clip_id\": 14, \"t0\": 3.5, \"t1\": 9.0}]}.",
        annotations(
            title = "Add to collection",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn add_to_collection(
        &self,
        Parameters(a): Parameters<AddToCollectionArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(write::add_to_collection(&self.ctx, a).await)
    }

    #[tool(
        description = "Take clips out of a collection (every range of each); the clips themselves are untouched. Returns an audit_id for undo. Example: {\"collection_id\": 2, \"clip_ids\": [14]}.",
        annotations(
            title = "Remove from collection",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn remove_from_collection(
        &self,
        Parameters(a): Parameters<RemoveFromCollectionArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(write::remove_from_collection(&self.ctx, a).await)
    }

    #[tool(
        description = "Rename a person (changes who they are called everywhere: search, days, the People page). Ask the user first. Returns the old and new name and an audit_id for undo. Example: {\"person_id\": 3, \"name\": \"Nora\"}.",
        annotations(
            title = "Rename person",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn set_person_name(
        &self,
        Parameters(a): Parameters<SetPersonNameArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(write::set_person_name(&self.ctx, a).await)
    }

    #[tool(
        description = "Merge two people who are the same person (e.g. named twice, or a face and a voice named separately): merge_person_id's faces and voices move to keep_person_id and merge_person_id goes away. Changes identities across the library, so ask the user first. Returns an audit_id; undo restores both. Example: {\"keep_person_id\": 3, \"merge_person_id\": 7}.",
        annotations(
            title = "Merge people",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn merge_people(
        &self,
        Parameters(a): Parameters<MergePeopleArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(write::merge_people(&self.ctx, a).await)
    }

    #[tool(
        description = "Correct clips' colour profile (dlog, dlog2, hlg, rec709, unknown) when detection got it wrong. The proxy, thumbnails, scene keyframes, face detection and people matching for those clips are redone in the background (minutes per clip), which can change who is recognised. Ask the user first. Returns an audit_id; undo restores the previous profile. Example: {\"clip_ids\": [12], \"profile\": \"dlog2\"}.",
        annotations(
            title = "Set colour profile",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn set_color_profile(
        &self,
        Parameters(a): Parameters<SetColorProfileArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(write::set_color_profile(&self.ctx, a).await)
    }

    // ---- agent editing (Phase 11) ----

    #[tool(
        description = "List the sequences (edits: ordered lists of clip ranges): sequence_id, title, number of items, total length. No arguments.",
        annotations(
            title = "List sequences",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_sequences(&self) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::list_sequences(&self.ctx).await)
    }

    #[tool(
        description = "One sequence's cut list in order: index, item_id, clip_id, clip name, t0/t1 (seconds from clip start), timecode, length, where it starts in the edit (record_in_s), note; plus its recent exports and renders. Example: {\"sequence_id\": 3}.",
        annotations(title = "Get sequence", read_only_hint = true, open_world_hint = false)
    )]
    async fn get_sequence(
        &self,
        Parameters(a): Parameters<edit::SequenceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::get_sequence(&self.ctx, a).await)
    }

    #[tool(
        description = "Start a new, empty sequence (an edit: an ordered list of clip ranges to export or render) and return its sequence_id. Returns an audit_id for undo. Example: {\"title\": \"Saturday recap\"}.",
        annotations(
            title = "Create sequence",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn create_sequence(
        &self,
        Parameters(a): Parameters<edit::CreateSequenceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::create_sequence(&self.ctx, a).await)
    }

    #[tool(
        description = "Add clips or clip ranges to a sequence, in order (at the end, or before index `at`). t0/t1 are seconds from clip start (a search moment's t0/t1, ideally cleaned with suggest_cut_points); omit both for the whole clip. Returns the new item_ids and an audit_id for undo. Example: {\"sequence_id\": 3, \"items\": [{\"clip_id\": 12, \"t0\": 3.5, \"t1\": 9.0}, {\"clip_id\": 14}]}.",
        annotations(
            title = "Add to sequence",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn add_to_sequence(
        &self,
        Parameters(a): Parameters<edit::AddToSequenceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::add_to_sequence(&self.ctx, a).await)
    }

    #[tool(
        description = "Reorder a sequence: give every item_id (from get_sequence) exactly once, in the new order. Returns an audit_id for undo. Example: {\"sequence_id\": 3, \"item_ids\": [41, 39, 40]}.",
        annotations(
            title = "Reorder sequence",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn reorder(
        &self,
        Parameters(a): Parameters<edit::ReorderArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::reorder(&self.ctx, a).await)
    }

    #[tool(
        description = "Take items out of a sequence (the clips themselves are untouched). Returns an audit_id for undo. Example: {\"sequence_id\": 3, \"item_ids\": [40]}.",
        annotations(
            title = "Remove from sequence",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn remove_from_sequence(
        &self,
        Parameters(a): Parameters<edit::RemoveFromSequenceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::remove_from_sequence(&self.ctx, a).await)
    }

    #[tool(
        description = "Trim a sequence item (new t0 and/or t1, seconds from clip start) or change its note. Returns an audit_id for undo. Example: {\"item_id\": 41, \"t0\": 4.2, \"t1\": 8.6}.",
        annotations(
            title = "Trim sequence item",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn set_sequence_item(
        &self,
        Parameters(a): Parameters<edit::SetSequenceItemArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::set_sequence_item(&self.ctx, a).await)
    }

    #[tool(
        description = "Export a sequence for an editor: `fcpxml` (Final Cut Pro, DaVinci Resolve), `otio` (OpenTimelineIO: Resolve, Premiere and Avid through adapters) or `edl` (CMX 3600, any NLE). The file references the ORIGINAL camera files with their own timecode and frame rate (23.976, 29.97 drop-frame, slow motion), colour profile tagged (D-Log / D-Log2 with the DJI LUT named), captions and transcript lines as markers. Evicted originals are downloaded from the backup first (that can take minutes: the answer is then state=running, poll get_output). Writes a new file only. Example: {\"sequence_id\": 3, \"format\": \"fcpxml\"}.",
        annotations(
            title = "Export sequence",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn export_sequence(
        &self,
        Parameters(a): Parameters<edit::ExportArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::export_sequence(&self.ctx, a).await)
    }

    #[tool(
        description = "Render a sequence to a shareable MP4 with ffmpeg (no editor needed): LUT applied, cuts or crossfades, optional music bed (ducked under speech) and burned-in captions, hardware (AMF) encoding when available. `source` originals (full quality; evicted ones are downloaded first) or draft (the local 1080p proxies, fast). Runs in the background: returns output_id with state=running; poll get_output for the path. Example: {\"sequence_id\": 3, \"source\": \"draft\", \"crossfade_s\": 0.5, \"captions\": true}.",
        annotations(
            title = "Render sequence",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn render_sequence(
        &self,
        Parameters(a): Parameters<edit::RenderArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::render_sequence(&self.ctx, a).await)
    }

    #[tool(
        description = "State of an export, render or Resolve hand-off: running (with progress 0-1), done (with the file path, length, frame rate, start timecode, downloaded clips) or failed (with the error). Example: {\"output_id\": 7}.",
        annotations(title = "Get output", read_only_hint = true, open_world_hint = false)
    )]
    async fn get_output(
        &self,
        Parameters(a): Parameters<edit::OutputArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::get_output(&self.ctx, a).await)
    }

    #[tool(
        description = "Hand a sequence to DaVinci Resolve: creates a NEW Resolve project (never touches existing ones) with a timeline at the sequence's rate, the original files imported, the DJI LUT (or a colour-space transform) on each log clip, and markers from captions and the transcript. Needs DaVinci Resolve Studio running with external scripting set to Local; otherwise the answer says so and gives an FCPXML to import (File > Import > Timeline). Ask the user first: it switches their Resolve to the new project. Example: {\"sequence_id\": 3} or {\"sequence_id\": 3, \"color\": \"cst\"}.",
        annotations(
            title = "Send to DaVinci Resolve",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn send_to_resolve(
        &self,
        Parameters(a): Parameters<edit::ResolveArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::send_to_resolve(&self.ctx, a).await)
    }

    #[tool(
        description = "Editing signals for one clip: shot quality (mean score 0-1 and the flagged seconds: blurry, shaky, fast_pan, overexposed, underexposed; from the proxy and the gimbal telemetry), speech pauses (where a cut doesn't clip a word), laughter and applause moments, notable scenes, and near-duplicate clips (similar-looking scenes elsewhere). The first call on a clip takes a few seconds. Example: {\"clip_id\": 12}.",
        annotations(
            title = "Get edit signals",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_edit_signals(
        &self,
        Parameters(a): Parameters<edit::SignalsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::get_edit_signals(&self.ctx, a).await)
    }

    #[tool(
        description = "Clean up in/out points before adding them to a sequence: each range is snapped to pauses between words (no mid-word cuts) and moved off blurry or shaky seconds at its edges; with target_s, the best-looking window of that length inside the range is picked. Returns t0/t1, quality 0-1 and why it moved. Example: {\"items\": [{\"clip_id\": 12, \"t0\": 3.4, \"t1\": 11.0, \"target_s\": 5}]}.",
        annotations(
            title = "Suggest cut points",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn suggest_cut_points(
        &self,
        Parameters(a): Parameters<edit::SuggestCutsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::suggest_cut_points(&self.ctx, a).await)
    }

    #[tool(
        description = "Find laughter or applause across clips, optionally by date and by people (then each moment lists which of them are seen or heard right then). For every clip of Nora laughing: {\"kind\": \"laughter\", \"people\": [3]}. A heuristic on the audio plus laughs written in transcripts: check moments with get_frames. Paginated by clips (`next_offset`). Example: {\"kind\": \"applause\", \"date_from\": \"2026-11-21\", \"date_to\": \"2026-11-21\"}.",
        annotations(
            title = "Find laughter or applause",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn find_sound_moments(
        &self,
        Parameters(a): Parameters<edit::SoundArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::find_sound_moments(&self.ctx, a).await)
    }

    #[tool(
        description = "Group clips that look alike (near duplicates: the same scene shot twice, several takes of one thing) by the similarity of their scenes' images, so an edit uses only the best one. Example: {\"date_from\": \"2026-11-21\", \"date_to\": \"2026-11-21\"} or {\"clip_ids\": [12, 13, 14]}.",
        annotations(
            title = "Find near duplicates",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn find_near_duplicates(
        &self,
        Parameters(a): Parameters<edit::DupArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        tool_result(edit::find_near_duplicates(&self.ctx, a).await)
    }

    #[tool(
        description = "Undo one of your changes by the audit_id a write tool returned (list_changes lists them). Each change can be undone once; changes made in the app can only be undone there. Example: {\"audit_id\": 57}.",
        annotations(
            title = "Undo a change",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn undo(&self, Parameters(a): Parameters<UndoArgs>) -> Result<CallToolResult, ErrorData> {
        tool_result(write::undo(&self.ctx, a).await)
    }
}

#[tool_handler]
impl ServerHandler for DailiesMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_server_info(
            rmcp::model::Implementation::new("dailies", env!("CARGO_PKG_VERSION"))
                .with_title("Dailies"),
        )
        .with_instructions(INSTRUCTIONS)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        resources::list(&self.ctx).await
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        Ok(resources::templates())
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        resources::read(&self.ctx, &request.uri)
            .await
            .map(Into::into)
    }
}

/// The tower service [`http_service`] returns.
pub type McpHttpService = StreamableHttpService<DailiesMcp, LocalSessionManager>;

/// The streamable-HTTP MCP endpoint, to be nested at [`MCP_PATH`] behind the service's
/// bearer-token and `Host` guards (P8-T1). Stateless (every POST stands alone, so the
/// stdio shim can forward line by line and nothing is kept between calls), JSON responses,
/// loopback `Host` names only, and **any** `Origin` refused: MCP clients are not browsers,
/// so a request carrying an `Origin` is a web page trying its luck.
pub fn http_service(ctx: McpContext, cancel: CancellationToken) -> McpHttpService {
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None)
        .with_allowed_hosts(["127.0.0.1", "localhost", "::1", "[::1]"])
        .enforce_origin_validation()
        .with_cancellation_token(cancel);
    let ctx = Arc::new(ctx);
    StreamableHttpService::new(
        move || {
            Ok(DailiesMcp {
                ctx: ctx.clone(),
                tool_router: DailiesMcp::tool_router(),
            })
        },
        Default::default(),
        config,
    )
}
