# Lorelei app: the plan every builder reads first

## What we are making
A real installable app (Android, Windows, macOS, Linux) where **the only setup is pasting a Fish Audio API key**. No server, no Docker, no account. Users download it from GitHub Releases, open it, paste their free Fish key, and press play.

Stack: **Tauri 2** (Rust core + the system web view). It's the same stack as Readest (27k stars), which ships apk/exe/AppImage/deb on its Releases page.

## How it works (the big idea)
The existing Lorelei web app (`ui/`) talks to a Python backend through `fetch('/api/...')` and loads `/audio/...`, `/covers/...`. In the app there is no backend. We move the backend **into the app** in two layers:

1. **Rust core (`src-tauri/src/`)**: storage (SQLite + files in the app data folder), importers (EPUB/PDF/text/HTML/links), segmentation, word alignment, Fish synthesis with word timings, the audio cache, and the job runner. It is a faithful port of `ref-python/` (read it; it is the reference behaviour, with tests).
2. **A tiny shim in the UI (`ui/assets/bridge.js`)** that implements the same `/api/...` contract by calling Rust commands (`invoke`) instead of HTTP. The existing UI code keeps calling `api.get('/api/library')` and works unchanged. Audio, cover and export files are served through Tauri's asset protocol (`convertFileSrc`).

So the UI does not change shape. It gets a new transport, plus one new first-run screen: "Paste your Fish key".

## Ownership (one builder per area; nobody edits another area)
| Area | Owner | Files |
| --- | --- | --- |
| Engine core: store, segment, align, speech, Fish client, audio cache, prefetch, jobs | engine | `src-tauri/src/{store,segment,align,speech,fish,engine,jobs}.rs` + tests |
| Importers: EPUB, PDF (text layer), DOCX, TXT/MD, HTML, links/articles, Gutenberg + Discover catalogue | import | `src-tauri/src/import/**` + tests |
| Commands + bridge + first-run key screen + playback wiring | shell | `src-tauri/src/{lib,commands}.rs`, `ui/assets/bridge.js`, `ui/index.html`, `ui/assets/onboarding.*` |
| Android native playback with screen off (queue of segment files, media notification) | audio | `vendor/tauri-plugin-native-audio-*` fork + `ui/assets/native-player.js` |
| Releases: GitHub Actions for all platforms, signing, version, README for normal people | release | `.github/workflows/*`, `README.md`, `docs/` |

The lead owns `PLAN.md`, `src-tauri/Cargo.toml` dependency merges, `tauri.conf.json` and the final integration.

## The API contract the bridge must serve (v1)
Read `ref-python/server.py` for exact request and response shapes. All of these must work:
- `GET /api/health`, `GET/PUT /api/settings`, `PUT /api/lexicon`, `GET/PUT /api/presets`
- `GET /api/library`, `POST /api/import` (file | url | text), `GET/PATCH/DELETE /api/docs/{id}`
- `GET /api/docs/{id}/seg/{i}` returns `{i,status,url,duration,words:[{t,a,b,s,e}]}` (synthesizes on demand, caches forever, prefetches the next 3)
- `GET /api/docs/{id}/ready`, `PUT /api/docs/{id}/progress`, bookmarks add/delete
- `POST /api/docs/{id}/export` (MP3 of a doc or chapter via concatenation; MP3 frames concatenate without ffmpeg), `GET /api/jobs/{id}`
- `GET /api/discover`, `POST /api/discover/add` (Gutenberg)
- `GET /api/voices`, `GET /api/voices/{id}` (Fish voice library)
- `GET /api/features` returns `{features:[], web:[]}` in v1. Plugins come in v1.1 (see below)

## Settled decisions
- **Fish key**: typed once on first launch and stored in the OS keychain (`keyring` crate; Android: an encrypted-preferences fallback). It never appears in logs. A "Test key" button makes one tiny free request and shows a clear result: works, wrong key, or Fish down.
- **Free models only**: `s3-pro-free` then `s2.1-pro-free`. A 402 or 404 moves to the next model. A paid model is never sent. If every free model refuses, the app says plainly "Fish has ended free voices; add credit at fish.audio or wait." It never charges silently.
- **Optional second key** (Settings → "AI features"): any OpenAI-compatible endpoint plus key. It unlocks conversations, Ask, Character Voices and translation in v1.1. Without it, those rows say they are off. Everything else works.
- **Data**: the app data folder (Tauri `app_data_dir`) holds `lorelei.db`, `docs/`, `audio/`, `covers/` and `exports/`. Same schema as `ref-python/store.py`.
- **Network from Rust, not the web view.** The web view's CSP blocks cross-origin fetches. All Fish, Gutenberg and article requests go through Rust (`reqwest` with rustls). That also keeps the key out of the web view.
- **Identifier** `app.lorelei.reader`, product name `Lorelei`, version from `tauri.conf.json`.
- **v1 scope**: import, read, listen with word highlighting, voices, speed, sleep timer, bookmarks, progress, offline, MP3 export, Discover (Gutenberg), Android background playback. **v1.1**: the 16 feature plugins ported from `ref-python/features/` (cast, ask, notes, ...). Notes, display settings, shelves and soundscape are mostly UI and come first.

## Rules for every builder
- Read `ref-python/` for behaviour and port it faithfully, including edge cases. Tests from `ref-python/test_core.py` must be ported as Rust tests, including the property tests (use `proptest`).
- Work only in your own files. Commit to your own branch (`git -c core.hooksPath=/dev/null commit`), small commits, no push, no rebase of others' work.
- Never print or commit a Fish key. Tests mock HTTP at the network edge (`wiremock` or a trait), plus at most a few real free requests when `FISH_API_KEY` is set in the environment.
- Low parallelism: `CARGO_BUILD_JOBS=3`. The box is shared.
- "Done" means: `cargo test` green, plus a real run proving it (output pasted in your report: numbers, file paths), plus one deliberately broken check that fails.
- Build tooling on this host: see `docs/BUILD-HOST.md`.
