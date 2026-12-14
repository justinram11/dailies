# Working with Dailies from an AI agent

Dailies exposes your footage library to AI agents (Claude Code, Claude Desktop, any MCP client) through its MCP server. [mcp.md](mcp.md) explains how to connect; this page is about **what to ask** and how the tools fit together. Everything runs on your computer; the agent sees what the app sees.

## What the agent can do

- **Look:** search what was said and what is visible, browse days and events, read transcripts, see who was there, look at still frames.
- **Organise:** tag clips, rate them, put clips (or parts of clips) into collections, rename and merge people, correct a clip's colour profile.
- **Edit:** build sequences (ordered clip ranges), clean the cut points, then export them for an editor (FCPXML, OpenTimelineIO, EDL), render a shareable MP4, or open them in a new DaVinci Resolve project.
- **Undo:** every change returns an `audit_id`; `undo` reverts it, `list_changes` shows what the agent changed.

It can't delete footage, files or people. Exports and renders only ever write new files. No tool does that, and "Forget this person" stays in the app.

Renaming or merging people and changing a colour profile are marked as **destructive** (they change who is recognised where, or make the app re-process clips), so a well-behaved client asks you before running them. Tagging, rating and collections are not; you can undo them all the same.

## Sample prompts

Copy these into Claude Code (with the `dailies` server connected) or Claude Desktop.

**Remembering**
- "What did I do last Saturday, and who was there? Give me the clips and times."
- "Summarise last weekend day by day, with the people in each event."
- "When did Nora last appear in my footage, and who was she with?"
- "Find the moment someone says 'happy birthday' and show me a frame from it."

**Finding**
- "Find shots of the kids on the beach in slow motion."
- "Which clips from November were recorded with two mics? List them with their length."
- "Show me everything I rated 4 stars or more this month."

**Organising**
- "Tag every clip with the kids at the beach as `beach` and `kids`."
- "Make a collection called 'Saturday selects' with the three best moments from last Saturday: just the seconds where something happens."
- "Rate the clips where Priya talks to camera 4 stars."
- "Person 7 and person 3 are both my mum. Merge them." (the client should ask you first)
- "Clip 128 looks flat and grey; it's probably D-Log M, not Rec.709. Fix its colour profile." (asks first; the app re-renders its proxy, thumbnails, keyframes and faces)

**Making videos**
- "Make a 90-second recap of last Saturday and render it with music from `C:\Users\me\Music\upbeat.mp3`."
- "Pull every clip of Nora laughing into a sequence."
- "Export the 'Saturday recap' sequence for DaVinci Resolve." / "Open it in Resolve." (the client should ask first)
- "Which clips from yesterday are near duplicates? Keep the sharpest one of each."
- "Make the recap tighter: no cut in the middle of a sentence, and drop anything shaky."

**Checking and undoing**
- "What did you change in my library today?"
- "Undo the tagging you just did."

## How the tools fit together

Ids are stable integers (`clip_id`, `event_id`, `person_id`, `collection_id`, `audit_id`). Times inside a clip are seconds from its start (`t0`, `t1`) plus `timecode` (`HH:MM:SS.mmm`); wall-clock times are local ISO 8601 with the clip's UTC offset (`at`). Lists page with `limit` / `offset` and return `total` and `next_offset`. Every result carries `next_steps`: one to four suggested follow-up calls with the real ids filled in.

### "What did I do last Saturday and who was there?"

1. `get_day({"date": "last saturday"})`. Relative days work (`today`, `yesterday`, `last saturday`, `Nov 22`); `list_days` also returns `today` with its weekday. The answer has:
   - `summary` (the day in a few sentences) and `events` (`event_id`, title, summary, start/end);
   - `people`: each named person with `source` (`seen`, `heard`, `seen + heard`) and, per clip, the time ranges they appear: `{"clip_id": 2, "ranges": [{"t0": 8.0, "t1": 9.25, "timecode": "00:00:08.000", "at": "2026-11-21T10:00:08+08:00", "source": "heard"}]}`;
   - `highlights` (notable scenes) and every clip in time order with its first spoken line.
2. `get_event({"id": …})` for one outing: its clips and the people in it, with ranges.
3. To show it: `get_frames({"clip_id": 2, "times": [8.0]})` returns JPEG stills; `get_transcript({"clip_id": 2, "t0": 5, "t1": 15})` the words around a moment.

A good answer cites clip ids and times: "10:00–10:06, *Morning at the beach* (clips 2 and 1): Nora is seen in both (clip 1 from 00:00:01.000), Priya is heard in clip 2 at 00:00:01.250 and 00:00:08.000."

### "Tag every clip with the kids at the beach"

1. Find them: `search({"query": "kids at the beach", "limit": 50})`. Search matches captions and images (what is visible) and transcripts (what is said); add filters if you know more (`"filters": {"people": [3, 5], "date_from": "2026-07-01"}` or `with:Nora` in the query). Page with `offset` until `next_offset` is null.
2. Check doubtful ones with `get_frames`.
3. `tag_clip({"clip_ids": [12, 14, 15], "tags": ["beach", "kids"]})` (up to 500 clips per call; tags are created as needed, matched ignoring case). The answer has `added` and an `audit_id`.
4. Verify: `search({"query": "", "filters": {"tags": ["beach"]}})` or type `tag:beach` in the app's search bar.
5. Changed your mind: `undo({"audit_id": …})`.

### Making a selects collection

1. `create_collection({"name": "Saturday selects"})` → `collection_id`.
2. `add_to_collection({"collection_id": 2, "items": [{"clip_id": 12, "t0": 3.5, "t1": 9.0}, {"clip_id": 14}]})`: whole clips or ranges, in order. Search moments give you `t0`/`t1` to reuse.
3. `get_collection({"collection_id": 2})` lists the items with clip names, times and timecodes. The app shows a clip's collections in its detail panel; search filters by `collection_id`.

### People

`list_people` → `get_person({"id": …})` (days, who they appear with, newest appearances with ranges). Naming new faces is done in the app's People page (a face group needs a human to say who it is); an agent can **rename** a person (`set_person_name`) or **merge** two people who are the same (`merge_people`, `keep_person_id` stays). Both are undoable.

### "Make a 90-second recap of last Saturday"

1. `get_day({"date": "last saturday"})`: events, highlights (notable scenes with `clip_id` + `t0`), people and clips. Pick 10–15 moments that tell the day in order: one or two per event, the highlights, people talking to camera (`get_transcript`), plus `find_sound_moments({"kind": "laughter", "date_from": D, "date_to": D})` for reactions.
2. Clean each range: `suggest_cut_points({"items": [{"clip_id": 12, "t0": 31.0, "t1": 45.0, "target_s": 6}, …]})` returns in/out points snapped to pauses between words and moved off blurry or shaky seconds (`target_s` picks the best window of that length). `get_edit_signals({"clip_id": 12})` shows why (flagged seconds, pauses, near duplicates: use one clip of each group).
3. `create_sequence({"title": "Saturday recap"})` → `add_to_sequence({"sequence_id": 3, "items": [{"clip_id": 12, "t0": 33.2, "t1": 39.1, "note": "arrival"}, …]})`. Check the total in the answer (`duration_s`) and trim with `set_sequence_item` or `remove_from_sequence` until it is about 90 s; `reorder` if the story reads better another way. `get_sequence` shows the cut list.
4. Make it:
   - `render_sequence({"sequence_id": 3, "crossfade_s": 0.5, "captions": true, "music_path": "C:\\Users\\me\\Music\\upbeat.mp3"})` → `output_id`; poll `get_output` until `done` and give the user the `path`. `"source": "draft"` renders from the proxies in seconds (good for a first look); the default reads the originals (downloading any that were evicted).
   - or `export_sequence({"sequence_id": 3, "format": "fcpxml"})` (Final Cut, Resolve), `"otio"`, `"edl"`: the file opens in the editor with the original camera files, their timecode and frame rate, D-Log/D-Log2 clips marked with the DJI LUT to use, scene captions and lines as markers;
   - or, after asking, `send_to_resolve({"sequence_id": 3})`: a new Resolve project with the timeline, LUTs and markers (Resolve Studio with external scripting on; otherwise the answer says so and hands over an FCPXML).

### "Pull every clip of Nora laughing"

1. `list_people` → Nora's `person_id` (say 3).
2. `find_sound_moments({"kind": "laughter", "people": [3]})`: laughter in clips where Nora is seen or heard; each moment's `people_at_moment` says whether she is on screen or speaking right then (keep those). Page with `offset` (`next_offset`) on a large library; add `date_from`/`date_to` to narrow it.
3. Check doubtful ones with `get_frames({"clip_id": …, "times": [t0]})` (the detector is a heuristic on the audio plus "haha" in transcripts: it can miss quiet laughs and take rhythmic noise for one).
4. `create_sequence({"title": "Nora laughing"})` and `add_to_sequence` with each moment padded by a second on each side (`suggest_cut_points` snaps the padding to pauses).

### Undo and history

`list_changes()` lists the agent's own changes, newest first, with a one-line summary and whether each can still be undone; `{"actor": "all"}` includes changes made in the app. `undo` works once per change and only on changes made over MCP; app changes are undone in the app (People → Recent changes, or the Undo link in a clip's Rating and tags section).

## Tips for agents

- Prefer `get_day` for "what happened on…", `search` for "find…", `get_person` for "when did I see…".
- Quote clip ids, timecodes and local times in answers so the user can jump there (the app's search bar and clip pages use the same times).
- People and events come from local models: a day still being processed has no summary yet (the result says so), and people appear only once the user has named them in the People page.
- `get_frames` is the way to check what a caption claims before tagging or rating.
- Ask before `set_person_name`, `merge_people`, `set_color_profile` and `send_to_resolve`.
- Times for sequences are the same `t0`/`t1` seconds every other tool uses; a whole clip is `{"clip_id": N}`. Exports take care of frame rates (23.976, 29.97 drop-frame, slow motion) and timecode; don't convert anything.
- Renders and exports can take a while when originals have to come back from the backup: the answer is then `state: running`; call `get_output` every few seconds.
