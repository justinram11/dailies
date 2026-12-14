# Connecting Claude to Dailies (MCP)

Dailies runs an [MCP](https://modelcontextprotocol.io) server inside the app (Phase 8), so Claude Code, Claude Desktop or any other MCP client can search and browse your footage the way the UI does. Agents can look at everything, and since M6 they can also tag, rate and collect clips, rename or merge people and correct a colour profile. Every change is recorded and can be undone; the ones that change identities or re-process clips are flagged so the client asks you first. **No tool deletes footage, files or people.** What to ask and how the tools chain together: [agents.md](agents.md).

Everything stays on this machine: the server listens on `127.0.0.1` only.

## Two ways to connect

| | stdio (recommended) | HTTP |
|---|---|---|
| The client runs | `dailies-mcp-stdio` (a small shim) | nothing; it calls `http://127.0.0.1:47811/mcp` |
| Token in the client's config | **no**: the shim reads it from the Dailies config folder | **yes**: `Authorization: Bearer <token>` |
| If Dailies isn't running | the shim starts the app minimised to the tray and waits for it | the client gets "connection refused" until you open Dailies |
| Works with | Claude Code, Claude Desktop, anything that speaks stdio | Claude Code and other clients that support streamable HTTP with custom headers |

The quickest way to get the exact text for your machine: open **Dailies → Status → Connect Claude (MCP)** and press a copy button, or run

```powershell
& "<path to>\dailies-mcp-stdio.exe" --print-config
```

which prints all three snippets below with your paths, port and token filled in.

### Where things are

- **The shim.** Installed: next to `Dailies.exe` (installer, P10-T1). From the repo: `cargo build -p dailies-mcp-stdio`, then `C:\path\to\dailies\target\debug\dailies-mcp-stdio.exe` (or `target\release\` after `cargo build --release`).
- **The config folder** (token, `service.json`, `launch.json`): `%APPDATA%\Dailies\` on Windows, `~/Library/Application Support/Dailies/` on macOS, or `$DAILIES_CONFIG_DIR` if you set it.
- **The token** is `api-token` in that folder: 64 hex characters, created on first start, one per install. `Get-Content $env:APPDATA\Dailies\api-token` shows it.
- **The port** is `[service] http_port` in `config.toml` (default `47811`).

## Claude Code

### stdio (recommended)

```powershell
claude mcp add --scope user dailies -- "C:\path\to\dailies\target\debug\dailies-mcp-stdio.exe"
```

`--scope user` makes it available in every project; leave it out to add it to the current project only. If you run Dailies with a non-default config folder, add `"--config-dir" "<folder>"` after the exe path.

Check it with `claude mcp list` (it should list `dailies` as connected) or `/mcp` inside Claude Code.

### HTTP

```powershell
$token = (Get-Content $env:APPDATA\Dailies\api-token).Trim()
claude mcp add --scope user --transport http dailies-http http://127.0.0.1:47811/mcp --header "Authorization: Bearer $token"
```

This writes the token into Claude Code's own config (`~/.claude.json` for user scope; `.mcp.json` for project scope, so **don't** use `--scope project` for the HTTP variant in a repository you share). The app must already be running.

## Claude Desktop

Claude Desktop starts local servers over stdio from its config file: **Settings → Developer → Edit Config**, or open it directly:

- Windows: `%APPDATA%\Claude\claude_desktop_config.json`
- macOS: `~/Library/Application Support/Claude/claude_desktop_config.json`

Add a `dailies` entry under `mcpServers` (keep any servers already there; backslashes are doubled in JSON):

```json
{
  "mcpServers": {
    "dailies": {
      "command": "C:\\path\\to\\dailies\\target\\debug\\dailies-mcp-stdio.exe",
      "args": []
    }
  }
}
```

Quit Claude Desktop completely (tray icon → Quit) and start it again; Dailies shows up under the tools (hammer) icon. Desktop's custom "connectors" are remote servers reached over the internet, which can't see `127.0.0.1`, so use the stdio entry above rather than the HTTP endpoint.

## How the token is handled

- **One bearer token per install** (`api-token`), the same one the `dailiesd` CLI uses for the local API. Every request to `/mcp` (and every other API route) must carry `Authorization: Bearer <token>`; anything else gets `401`.
- **stdio:** the shim reads the token from the config folder on each (re)connect. Nothing secret goes into the client's config, and a new token is picked up automatically.
- **HTTP:** the client stores the token. Treat that config like a password file.
- **Rotating it:** quit Dailies, delete `api-token`, start Dailies (it writes a new one), then re-run the HTTP `claude mcp add` command. stdio clients need nothing.
- **Other guards:** the listener binds `127.0.0.1` only; the `Host` header must be `127.0.0.1:<port>`, `localhost:<port>` or `[::1]:<port>` (blocks DNS-rebinding tricks); and any request to `/mcp` carrying an `Origin` header is refused (`403`), so no web page, not even the app's own webview, can drive the MCP server from a browser.

## What the shim does

`dailies-mcp-stdio` is a transparent pipe: each JSON-RPC line from the client is POSTed to `/mcp`, each answer is written back as one line on stdout (diagnostics go to stderr, which clients keep in their MCP logs). When Dailies isn't running it starts it the way the app registered itself in `%APPDATA%\Dailies\launch.json` (`Dailies.exe --hidden`, i.e. minimised to the tray), waits up to 60 s for it to answer, and carries on. If you quit Dailies mid-session, the next request starts it again. The app keeps running after the agent disconnects, like it does when you close its window.

Options: `--config-dir DIR`, `--no-start` (fail with a clear error instead of starting the app), `--start-timeout SECS`, `--print-config`. `DAILIES_APP=<path to Dailies.exe>` overrides which app to start. Before the app has run once there is no `launch.json`; the shim then looks for `dailies.exe` next to itself.

## Tools

Times inside a clip are seconds from the clip start (`t0`, `t1`) plus `timecode` (`HH:MM:SS.mmm`); wall-clock times are local ISO 8601 with the clip's UTC offset (`at`); ids are stable integers (`clip_id`, `event_id`, `person_id`, `collection_id`, `audit_id`). Lists take `limit`/`offset` and return `total` and `next_offset`. Every read result carries `next_steps`: a few suggested follow-up calls with the real ids filled in. Each tool's description has a short example.

### Read tools (annotated `readOnlyHint`)

| Tool | What it returns |
|---|---|
| `search(query, filters?, limit?, offset?, sort?)` | Moments, best first, from what was said **and** what is visible (M4: transcripts and captions by keyword, plus caption, transcript and image vectors): `clip_id`, `t0`/`t1`, `timecode`, `at`, `why` (`said` / `seen` / `caption`), transcript `text` and scene `caption` with `**hits**`, speakers; plus `read_as` (how the query was understood: words, filter chips, notes, including "still loading" while the search models warm up). Filters can be typed in the query (`last weekend`, `slow-mo`, `two mics`, `dlog`, `with:Nora`, `tag:beach`, `rating:4`, `longer than 30s`, `file:0017`) or passed as `filters {date_from, date_to, profiles, slowmo, speech, audio_setups, lang, people, tags, min_rating, collection_id, min_duration_s, max_duration_s, file}`. |
| `list_days(from?, to?)` | `today` (local date and weekday), then shooting days newest first: date, weekday, clips, footage seconds, first/last clip time, clips with speech, transcript lines, profiles, whether a summary exists. |
| `get_day(date)` | `date` is `YYYY-MM-DD` or one relative day (`yesterday`, `last saturday`, `Nov 22`). The day summary, events, highlights, **people** (each named person seen or heard that day with, per clip, the time ranges: `t0`/`t1`/`timecode`/`at`) and the clips in order with time, length, profile, slow motion, mic setup, speech, first spoken line. A day still being processed has no summary yet and says so. |
| `get_event(id)` | An event's title, summary, start/end, the people in it (with clip and time ranges) and its clips. |
| `list_clips(from?, to?)` | Clips newest first. |
| `get_clip(clip_id)` | Metadata, colour profile and its source, mic setup, your rating, tags and collections, transcript summary, speakers, people, scenes, processing state, backup/storage state, every file with its absolute path. |
| `get_transcript(clip_id, t0?, t1?, words?)` | Timed, speaker-attributed lines (`low_conf` marks unsure ones), optionally word times. |
| `list_people()` / `get_person(id)` | Named people with how they are recognised (`source`: `seen`, `heard`, `seen + heard`; `seen_clips`, `heard_clips`), first/last seen, who they appear with, and their latest 30 appearances with time ranges (`t0`/`t1`/`timecode`/`source`). Empty with a note (how many face and voice groups wait for a name) until the user names someone in the People page. `get_clip` lists the clip's people the same way and `get_day` the day's. Read-only: embeddings and exemplars are never returned. |
| `get_frames(clip_id, times[], width?)` | Up to 6 JPEG stills, LUT applied like the app shows them, decoded from the local proxy (works when the original is only in the backup). |
| `library_stats()` | `today`, totals, date range, hours, storage by kind, transcription coverage, people, events, tags, collections, rated clips, processing backlog, backup coverage. |
| `list_tags()` / `list_collections()` / `get_collection(collection_id)` | Your tags with clip counts; your collections; a collection's items in order (clip, date, `at`, and `t0`/`t1`/`timecode` for ranges). |
| `list_changes(actor?, limit?, offset?)` | Recent changes, newest first: `audit_id`, time, action, a one-line summary, `undone`, `undoable`. Default: the agent's own (`actor: "mcp"`); `"all"` adds the app's. |

### Write tools (guarded)

Each one calls the same function the app uses, records one `audit_log` row with actor `mcp` and returns `{"ok": true, "audit_id": N, …, "next_steps": [… "undo({\"audit_id\": N}) reverts this change"]}`. None has `readOnlyHint`; all are `openWorldHint: false`. Bad input (unknown id, empty tag, rating 7, a range with only `t0`) is a tool error the agent can read, and changes nothing.

| Tool | What it does | `destructiveHint` |
|---|---|---|
| `tag_clip(clip_ids, tags)` / `untag_clip(clip_ids, tags)` | Add / remove tags (created as needed, matched ignoring case; up to 500 clips). Shown in the clip panel; search `tag:beach`. | no |
| `set_rating(clip_ids, rating)` | 0–5 stars, `null` clears. Search `rating:4` = 4 or more. | no |
| `create_collection(name)` | A new empty manual collection. | no |
| `add_to_collection(collection_id, items)` / `remove_from_collection(collection_id, clip_ids)` | Append whole clips or `t0`–`t1` ranges in order (an identical item is skipped); take clips out. | no |
| `set_person_name(person_id, name)` | Rename a person everywhere. | **yes** |
| `merge_people(keep_person_id, merge_person_id)` | Fold one person into another (faces and voices move over, then everything is re-matched). | **yes** |
| `set_color_profile(clip_ids, profile)` | Correct the colour profile; proxy, thumbnails, keyframes, faces and people are redone for those clips. | **yes** |
| `undo(audit_id)` | Revert one change made over MCP, once. Changes made in the app are refused (undo them in the app). | **yes** |

### Editing tools (Phase 11)

Sequences are edits: ordered lists of clip ranges. The sequence tools are audited and undoable like the write tools above; exports and renders write **new files only** (never over an existing one) in the folder you give, else the export folder (Settings, default `<library>/exports`).

| Tool | What it does | Annotations |
|---|---|---|
| `list_sequences()` / `get_sequence(sequence_id)` | Your sequences; one sequence's items in order (`item_id`, clip, `t0`/`t1`, timecode, length, `record_in_s`, note) and its recent outputs. | read-only |
| `create_sequence(title, note?)` | A new empty sequence. | write, not destructive |
| `add_to_sequence(sequence_id, items, at?)` | Append (or insert before index `at`) whole clips or `t0`–`t1` ranges. | write, not destructive |
| `reorder(sequence_id, item_ids)` / `remove_from_sequence(sequence_id, item_ids)` / `set_sequence_item(item_id, t0?, t1?, note?)` | New order (every item once); take items out; trim or annotate one. | write, not destructive |
| `export_sequence(sequence_id, format, out_dir?, fps?, drop_frame?)` | `fcpxml` (FCPXML 1.10: Final Cut Pro, DaVinci Resolve), `otio` (OpenTimelineIO JSON) or `edl` (CMX 3600). References the **original** camera files with their own timecode and frame rate; evicted originals are downloaded from the backup first (the answer is then `state: running`: poll `get_output`). Colour profile tagged, captions and transcript lines as markers. | write (a new file), not destructive |
| `render_sequence(sequence_id, source?, out_dir?, crossfade_s?, music_path?, music_db?, captions?, height?)` | An MP4 with ffmpeg: DJI LUT on log clips, HLG tone-mapped, cuts or crossfades, music ducked under speech, burned-in captions, AMF hardware encoding when available. `source`: `originals` (downloads evicted ones) or `draft` (local proxies). Returns `output_id` at once. | write (a new file), not destructive |
| `get_output(output_id)` | `running` (progress 0–1), `done` (path, length, fps, start timecode, downloaded clips, encoder) or `failed` (error). | read-only |
| `send_to_resolve(sequence_id, color?, project_name?)` | A **new** DaVinci Resolve project with the timeline, the originals, the DJI LUT (or `cst`: a colour-managed project with input colour spaces) and markers. Needs Resolve **Studio** running with *Preferences → System → General → External scripting: Local*; otherwise it says so and gives an FCPXML to import. It switches Resolve to the new project, so a client should ask first. | write, not destructive, open-world |
| `get_edit_signals(clip_id, min_similarity?)` | Shot quality (mean score and the flagged seconds: `blurry`, `shaky`, `fast_pan`, `overexposed`, `underexposed`), pauses between words, laughter/applause, notable scenes, near-duplicate clips. | read-only |
| `suggest_cut_points(items)` | Ranges snapped to pauses between words and off weak seconds at the edges; with `target_s`, the best window of that length. | read-only |
| `find_sound_moments(kind, date_from?, date_to?, people?, clip_ids?)` | Laughter or applause across clips; with `people`, each moment says who is seen or heard right then ("every clip of Nora laughing"). Paged by clips. | read-only |
| `find_near_duplicates(date_from?, date_to?, clip_ids?, min_similarity?)` | Groups of clips that look alike (scene image embeddings). | read-only |

Not offered, on purpose: deleting or evicting media, deleting sequences or exported files, "Forget this person" (it deletes biometric data and can't be undone), naming unnamed face or voice groups (a person has to look at them; the People page asks).

Resources: `dailies://day/{date}` and `dailies://clip/{id}` as markdown summaries (the 30 most recent days are listed).

A trimmed example, `search` with `{"query": "microphone"}` on the fixture card:

```json
{"read_as":{"mode":"text","words":["microphone"]},"total":2,"offset":0,"next_offset":null,
 "moments":[{"clip_id":16,"clip":"DJI_20261125084401_0017_D.MP4","date":"2026-11-24",
   "at":"2026-11-24T16:44:02-08:00","t0":0.0,"t1":13.18,"timecode":"00:00:01.198",
   "why":["said","seen","caption"],
   "text":"Alright, we've now got potentially another **microphone**. · And the other **microphone**.",
   "caption":"A static shot of a room corner showing a black tripod, a pink tissue box, …",
   "speakers":["Speaker 1"]}, …]}
```

`t0`/`t1` is the whole moment (a scene can be 20 s); `timecode` and `at` point at where it matched (the first matched spoken line, else the start of the scene). With `{"query": "kids on a bench"}` (no caption says "kids") the first two moments are 0003 and 0005 with `"why":["seen"]` and their captions.

## Try it

Ask Claude things like:

- "Search my Dailies footage for when someone mentions the microphone, and show me a frame from that moment."
- "Find the clip where the kids sit on a bench next to a scooter."
- "What did I shoot last weekend? List the days and summarise what was said."
- "Which clips have two mics? Give me the transcript of the longest one with timestamps."
- "How much footage is in the library, and is it all backed up?"
- "What did I do last Saturday and who was there?"
- "Tag every clip with the kids at the beach as `beach`." (then: "what did you change?", "undo that")

More prompts and the workflows behind them: [agents.md](agents.md).

## Troubleshooting

- **`claude mcp list` shows "Failed to connect"**: run the shim by hand: `& "<path>\dailies-mcp-stdio.exe" --no-start`, then type `{"jsonrpc":"2.0","id":1,"method":"tools/list"}` and Enter. It prints a JSON answer, or an error saying what's wrong (not running, no `launch.json`, token refused).
- **"doesn't know how to start it"**: open the Dailies app once (it writes `launch.json`), or set `DAILIES_APP`.
- **HTTP 401**: the token in the client's config is old; re-add it. **403**: the client sends an `Origin` header or an unexpected `Host` (proxies); use the stdio shim instead.
- Agents see the library as the app does; if a clip says "not transcribed yet", Whisper hasn't processed it (Status page shows the backlog).
