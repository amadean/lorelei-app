//! Plugins: everything beyond reading aloud. Each plugin is one module here plus, when it has
//! UI, `ui/assets/features/<name>.js` (+ `.css`). The registry below is the only list.
//!
//! The app routes `/api/<name>/...` to the plugin named `<name>` and lists the plugins in
//! `GET /api/features` so the web view loads their scripts. A plugin cannot break another one:
//! a failing schema or a panicking handler is reported for that plugin alone.

pub mod kit;
// PLUGIN-MODULES-BEGIN (one line per plugin; builders append here)
pub mod wordcount;
pub mod notes;
pub mod display;
pub mod shelves;
pub mod queue;
pub mod soundscape;
pub mod pronounce;
pub mod explore;
pub mod sources;
pub mod voicelab;
pub mod voicedesign;
pub mod ask;
pub mod cast;
pub mod translate;
pub mod podcast;
pub mod scan;
// PLUGIN-MODULES-END

use kit::{Kit, Plugin, Reply, Request};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::OnceLock;

/// Every plugin the app ships, in load order. Add a plugin by adding its module and one line.
pub fn registry() -> &'static [Plugin] {
    static ALL: OnceLock<Vec<Plugin>> = OnceLock::new();
    ALL.get_or_init(|| {
        #[allow(unused_mut)]
        let mut all: Vec<Plugin> = Vec::new();
        // PLUGINS-BEGIN (one line per plugin; builders append here)
        all.push(wordcount::plugin());
        all.push(notes::plugin());
        all.push(display::plugin());
        all.push(shelves::plugin());
        all.push(queue::plugin());
        all.push(soundscape::plugin());
        all.push(pronounce::plugin());
        all.push(explore::plugin());
        all.push(sources::plugin());
        all.push(voicelab::plugin());
        all.push(voicedesign::plugin());
        all.push(ask::plugin());
        all.push(cast::plugin());
        all.push(translate::plugin());
        all.push(podcast::plugin());
        all.push(scan::plugin());
        // PLUGINS-END
        all
    })
}

/// Startup errors per plugin (a schema that would not apply), shown in `/api/features`.
static STARTUP: OnceLock<HashMap<&'static str, String>> = OnceLock::new();

/// Run every plugin's schema once. Called when the app state is ready.
pub fn setup(kit: &Kit) {
    let mut errors = HashMap::new();
    for p in registry() {
        if let Err(e) = kit.execute_schema(p.schema) {
            errors.insert(p.name, e);
        }
    }
    let _ = STARTUP.set(errors);
}

/// `GET /api/features`: what loaded, and which web assets to fetch.
pub fn features() -> Value {
    let startup = STARTUP.get();
    let mut features = Vec::new();
    let mut web = Vec::new();
    for p in registry() {
        let error = startup.and_then(|m| m.get(p.name)).cloned();
        let ok = error.is_none();
        features.push(json!({ "name": p.name, "title": p.title, "ok": ok, "web": p.web, "css": p.css, "error": error }));
        if ok && p.web {
            web.push(json!({ "name": p.name, "css": p.css }));
        }
    }
    json!({ "features": features, "web": web })
}

/// Route `/api/<name>/<rest...>` to its plugin. `None` = no such plugin (the caller 404s).
pub async fn route(kit: &Kit, name: &str, req: Request<'_>) -> Option<Reply> {
    let plugin = registry().iter().find(|p| p.name == name)?;
    if STARTUP.get().and_then(|m| m.get(plugin.name)).is_some() {
        return Some(Reply::err(503, format!("The {} feature could not start on this device.", plugin.title)));
    }
    // A panicking plugin answers 500 instead of taking the app down.
    let fut = std::panic::AssertUnwindSafe((plugin.handle)(kit, req));
    Some(match futures::FutureExt::catch_unwind(fut).await {
        Ok(reply) => reply,
        Err(_) => Reply::err(500, format!("The {} feature hit a problem. Try again.", plugin.title)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_plugin_name_is_a_safe_folder_and_route_name_and_unique() {
        let mut seen = std::collections::HashSet::new();
        for p in registry() {
            assert!(crate::media::safe_feature(p.name).is_some(), "{} is not a safe plugin name", p.name);
            assert!(seen.insert(p.name), "{} is registered twice", p.name);
            assert!(!p.title.trim().is_empty(), "{} has no title", p.name);
            if !p.schema.trim().is_empty() {
                for stmt in p.schema.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                    let lower = stmt.to_lowercase();
                    if let Some(rest) = lower.strip_prefix("create table if not exists ") {
                        assert!(rest.starts_with(&format!("{}_", p.name)), "{}: table not prefixed with the plugin name: {stmt}", p.name);
                    }
                }
            }
        }
    }

    #[test]
    fn every_plugin_with_web_ships_its_script() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../ui/assets/features");
        for p in registry().iter().filter(|p| p.web) {
            assert!(ui.join(format!("{}.js", p.name)).is_file(), "{} says web but has no {}.js", p.name, p.name);
            if p.css {
                assert!(ui.join(format!("{}.css", p.name)).is_file(), "{} says css but has no {}.css", p.name, p.name);
            }
        }
    }
}
