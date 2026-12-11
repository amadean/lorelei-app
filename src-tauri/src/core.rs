//! The engine core: storage, segmentation, word alignment, speech preparation, language
//! detection, the Fish client, the audio cache/prefetch engine and the job runner.
//!
//! Each module is a faithful port of the matching `ref-python/` module. The Tauri command
//! layer (`lib.rs`, owned by the shell builder) wires these to `invoke` calls; nothing here
//! depends on Tauri.
//!
//! ```no_run
//! use lorelei_lib::core::{engine::Engine, fish::FishClient, jobs::Jobs, store::Store};
//! use std::sync::Arc;
//!
//! # async fn demo() -> anyhow::Result<()> {
//! let store = Arc::new(Store::open("/tmp/lorelei-data")?);
//! let fish = Arc::new(FishClient::new("fish-api-key")); // from the keychain
//! let engine = Arc::new(Engine::new(store.clone(), fish));
//! let jobs = Jobs::new(store, engine);
//! let job = jobs.start_export("doc-id", None, None);
//! # let _ = job;
//! # Ok(())
//! # }
//! ```

pub use crate::{align, engine, fish, jobs, lang, segment, speech, store};
