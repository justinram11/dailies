# Dailies

> Shoot a lot. Come home. Plug in the card. It's already sorted.

**Dailies** is a free app that organises your home videos for you. Plug in your camera and Dailies copies the clips, checks every byte, and works out what's in them: what was said, what's on screen, and who's there. Then you can find any moment by typing what you remember, like *"blowing out the birthday candles"* or *"when grandma said happy birthday"*.

Everything runs **on your own computer**. Your videos aren't uploaded anywhere unless you turn on backup to your own Google Drive or disk.

The name comes from film-making: *dailies* are the raw footage from a day of shooting, watched that same evening.

![The library: every clip, grouped by day](docs/images/library.jpg)

> The screenshots show a demo library of 16 clips of the author, processed by Dailies on his own computer. The People screenshot uses made-up sample data.

---

## What it does

### 1. Imports by itself

Plug in the camera or its memory card. Dailies notices it, copies every clip into your library, and checks each copy against the original before saying it's safe. Nothing on the card is changed. You can also import a folder of phone videos (from iCloud, Google Photos or a phone-sync folder).

### 2. Understands your footage

Once the clips are copied, Dailies works through them in the background with AI models that run on your computer:

- **Transcripts** of everything that was said
- **Who's talking**, and the same voice recognised across clips
- **Faces**, grouped so you only name each person once
- **Scene descriptions**: a sentence or two about what's happening in each shot
- **Day stories**: each day split into events (*"Walk along the harbour"*, *"Dinner at the fish restaurant"*) with a short summary

![A day with its story and events, written by Dailies](docs/images/days.png)

### 3. Finds any moment

Type what you remember into the search bar. Dailies searches what was **said**, what was **seen** and **who** was there, and takes you straight to that second of the clip.

![Search results for "walking down a street with a microphone"](docs/images/search.jpg)

You can narrow a search with a person (`with:Justin`), a tag (`tag:beach`), a date (`last saturday`) or slow motion.

### 4. Shows everything about a clip

Play it with the right colour look for your camera, read the transcript, jump to any scene, rate it, tag it, and see all its camera settings.

![A clip with its transcript, scene descriptions and who is in it](docs/images/clip.jpg)

### 5. Knows your people

Name a face once and Dailies finds that person in every clip. It asks short questions when it isn't sure, like *"Are this face and this voice the same person?"*.

![The People page (sample data)](docs/images/people.png)

### 6. Helps you make videos

Put the best moments into a **sequence**, trim them, and then either:

- render a quick **MP4** to share, or
- export a timeline (**FCPXML**, **OpenTimelineIO** or **EDL**) to finish in Final Cut Pro, DaVinci Resolve or Premiere, or
- send it straight to **DaVinci Resolve** as a new project.

![A sequence ready to export](docs/images/sequences.png)

### 7. Works with AI assistants

Dailies has a built-in [MCP](https://modelcontextprotocol.io) server, so assistants like Claude can search your library and help you organise it. Ask *"What did we do last Saturday, and who was there?"* or *"Make a 90-second recap of our trip"*. The assistant sees only what the app shows, can't delete anything, and every change it makes can be undone. See [docs/agents.md](docs/agents.md) for example prompts and [docs/mcp.md](docs/mcp.md) to connect.

### 8. Backs up your originals

Dailies can copy your original clips and your library to **your own Google Drive** or to an **external disk or NAS**, and checks every backup copy. When your computer runs low on space, it can remove local originals that are safely backed up and download them again when you need them. See [docs/google-drive.md](docs/google-drive.md).

---

## What you need

| | |
|---|---|
| **Computer** | Windows 11 (64-bit). Windows 10 may work but isn't tested. macOS isn't supported yet; see [docs/macos-build.md](docs/macos-build.md). |
| **Graphics** | A recent GPU with Vulkan support (AMD, NVIDIA or Intel). |
| **Memory for the big AI model** | Scene descriptions and day stories use a large model that needs about **24 GB of GPU memory**. Without that, everything else still works: import, transcripts, faces, voices and search. You just won't get scene descriptions or day stories. |
| **Disk** | Room for your videos, plus about 30 GB for the AI models. |
| **Camera** | Made for the **DJI Osmo Pocket 4 Pro**: Dailies reads all its metadata, colour profiles (D-Log, D-Log2, HLG) and slow motion. Phone videos (iPhone and Android) can be imported from a folder. More cameras are planned. |

---

## Install

1. Download `Dailies_x.y.z_x64-setup.exe` from the [Releases](https://github.com/justinram11/dailies/releases/latest) page.
2. Run it. It installs just for you (no admin rights needed). The installer isn't code-signed yet, so Windows may say "Windows protected your PC": click **More info**, then **Run anyway**.
3. Open Dailies. The first-run guide asks where to keep your library and which AI models to download. You can skip any model and add it later in **Settings**.

**Colour LUTs (optional, for DJI D-Log footage):** download DJI's free LUTs for your camera from DJI's website and put the `.cube` files in your library's `luts` folder. Dailies uses them to show log footage in normal colour.

## First steps

1. **Plug in your camera** (or its card). Dailies starts importing by itself and shows progress at the top right.
2. **Let it process.** Transcripts appear first, then faces, then scene descriptions. How long this takes depends on your computer and how much you filmed.
3. **Open People** and name the faces Dailies found.
4. **Search** for something you remember.
5. **Turn on backup** in **Status → Backup** if you'd like copies in Google Drive or on a disk.

---

## Privacy

- Your videos, transcripts, faces and search history stay **on your computer**.
- The AI models run **locally**. Nothing is sent to an AI service.
- Dailies only goes online to download the models you choose, and to back up to the place you choose.
- Google Drive backup uses **your own** Google sign-in app. Dailies can only see the files it made in your Drive.

---

## Build from source

You need Rust (stable), Node.js with pnpm, and the Visual Studio C++ build tools. [`scripts/bootstrap.ps1`](scripts/bootstrap.ps1) installs everything, including FFmpeg, ExifTool, rclone and the AI runtimes:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\bootstrap.ps1
```

Run the app in development mode:

```powershell
pnpm -C app install
pnpm -C app tauri dev
```

Run all checks (formatting, lint, tests):

```powershell
powershell -File scripts\ci.ps1
```

Build the Windows installer:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\build-installer.ps1
```

**Try the interface without any footage.** This opens a browser preview filled with made-up data:

```powershell
pnpm -C app dev
```

Then open <http://127.0.0.1:1420/>. With the preview running, `node scripts/readme-screenshots.mjs` retakes the screenshots in this README.

More detail, including test fixtures and optional tests with real models, is in [docs/dev-setup.md](docs/dev-setup.md).

### How it's built

| Part | What it is |
|---|---|
| `app/` | The desktop app: Tauri 2 with a React interface |
| `crates/dailies-core` | Library, database (SQLite), settings, model downloads |
| `crates/dailies-ingest` | Card detection, copying and verifying, camera metadata |
| `crates/dailies-media` | Proxies, thumbnails, colour LUTs |
| `crates/dailies-ai` | Transcripts, speakers, faces, scene descriptions, events |
| `crates/dailies-search` | Keyword and meaning-based search |
| `crates/dailies-edit` | Sequences, exports, renders, DaVinci Resolve |
| `crates/dailies-backup` | Backup, restore and freeing up space (through rclone) |
| `crates/dailies-mcp`, `dailies-mcp-stdio` | The MCP server for AI assistants |
| `crates/dailies-service`, `dailiesd` | The background service and its command-line tool |

---

## Contributing

Bug reports and pull requests are welcome. Please open an issue first for anything big, so we can agree on the approach. By sending a pull request you agree that your contribution is licensed under the same license as the project (AGPL-3.0-or-later).

## License

Dailies is free software, licensed under the **GNU Affero General Public License v3.0 or later**. See [LICENSE](LICENSE).

In plain words: you can use, study, change and share Dailies for free, including at work. If you share a changed version, or run a changed version as a service for other people, you must make your source code available under the same license.

Dailies uses other open source programs and AI models, each with its own license. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). In particular, the face-recognition models are for **non-commercial use only**.

DJI and Osmo are trademarks of SZ DJI Technology Co., Ltd. Dailies isn't affiliated with DJI.
