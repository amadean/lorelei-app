# Porting a web-version feature into the app

The web version of Lorelei (`ref-python/`) had 16 feature plugins: each was a Python file in
`ref-python/features/<name>.py` with an `APIRouter(prefix="/api/<name>")`, plus
`ui/assets/features/<name>.js` (+ `.css`). The JS is already in this repo, unchanged. Porting
a feature means rewriting its Python file in Rust against the app's plugin kit. Change the JS
only where the app genuinely differs from the web.

## The contract (read these files first)
- `src-tauri/src/plugins/kit.rs`: everything a plugin may use. It mirrors `ref-python/kit.py`
  one for one: `doc`, `doc_text`, `save_new_doc`, `update_doc_body`, `set_doc_extra`,
  `has_llm`/`llm`/`llm_json` (the user's own OpenAI-compatible endpoint from Settings),
  `segment_entry`, `synthesize`, `voices`, `default_voice`, `fish_key`, `start_job`
  (+ `Progress`), `feature_dir`, `file_url`, `kv_get`/`kv_set`, `execute_schema`, `with_db`.
- `src-tauri/src/plugins/wordcount.rs`: the template. It has a `plugin()` value, a `handle`
  that matches `(method, parts)`, and tests that go through the real router
  (`plugins::route`) on a real temp-dir `AppState`. Copy its test helpers.
- `src-tauri/src/plugins/mod.rs`: register a plugin with one `pub mod <name>;` line between the
  `PLUGIN-MODULES` markers and one `all.push(<name>::plugin());` line between the `PLUGINS`
  markers. Nothing else in that file changes.

## Rules
1. **Same API, same JSON.** Each route the Python file had keeps its path, method, request
   fields and response shape. The JS depends on them. Errors are `Reply::err(status, "plain
   sentence")`. The UI shows that sentence to people, so keep the Python's wording.
2. **Files the web view loads** (audio previews, spoken answers, quote cards, covers) go in
   `kit.feature_dir(name)` and are returned as `kit.file_url(name, file)` = `/files/<name>/<file>`.
   File names use `[A-Za-z0-9._-]`, start alphanumeric, and are at most 128 chars. The bridge makes
   them loadable on every platform. Never return absolute paths or `/api/...` file routes.
3. **Downloads** (Markdown export, MP3s): write the file to `feature_dir` and return its
   `file_url`. The JS opens `/files/...` links through the bridge. Anywhere the JS used
   `href="/api/<name>/..."` for a file, change it to fetch the URL from your route first.
4. **AI features** (`kit.llm*`): when `!kit.has_llm()`, answer 409 with `kit::NO_LLM`. The JS
   shows that message. Ask, Character Voices, translation, soundscape moods and narrator design all depend
   on this, and everything else must work without an AI key.
5. **Tables**: `schema` strings with `create table if not exists <name>_...` only (a registry
   test enforces the prefix). Same columns as the Python `SCHEMA`.
6. **Network**: `reqwest` (already a dependency, rustls). Same polite user agent and rate
   limits as the Python. Never send the Fish key anywhere but `https://api.fish.audio`.
7. **No new native dependencies** that won't build for Android and Windows. Pure-Rust crates
   only; if you need one, say so in your report. `image` with default-features off plus
   png/jpeg is fine.
8. **Tests are the proof.** Port the Python feature's tests (`ref-python/tests/test_<name>.py`, fixtures in
   `ref-python/tests/fixtures/`) to Rust.
   Property tests go in `proptest`. At least one test per route goes through
   `plugins::route` on a real temp-dir state. Mock external HTTP with `wiremock` (already a
   dev dependency) and never hit Fish or an LLM in default tests. A live check behind
   `#[ignore]` is welcome.
9. **One deliberate break.** Break one rule your tests guard, show the failing test, restore it.
10. Build on this shared host: `export CARGO_TARGET_DIR=$HOME/.cache/lorelei-cargo-target
    CARGO_BUILD_JOBS=3` and wrap every cargo call in `flock $HOME/.cache/lorelei-cargo.lock`.
    Several builders share the box.
