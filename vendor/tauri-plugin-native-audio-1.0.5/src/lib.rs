use tauri::{
    plugin::{Builder, TauriPlugin},
    Runtime,
};

#[cfg(target_os = "android")]
const PLUGIN_IDENTIFIER: &str = "app.tauri.nativeaudio";

#[cfg(target_os = "ios")]
tauri::ios_plugin_binding!(init_plugin_native_audio);

/// Desktop-only command stubs: the queue is a native mobile feature.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod commands;

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    #[allow(unused_mut)]
    let mut builder = Builder::new("native-audio");

    // On Android/iOS the invoke falls through to the native plugin (Kotlin/Swift) which
    // implements these. On desktop there is no native queue, so the commands exist only to
    // fail with a clear message instead of "command not found".
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        builder = builder.invoke_handler(tauri::generate_handler![
            commands::set_queue,
            commands::append_to_queue,
            commands::skip_to,
            commands::get_queue_state,
        ]);
    }

    builder
        .setup(|_app, _api| {
            #[cfg(target_os = "android")]
            {
                let _ = _api.register_android_plugin(PLUGIN_IDENTIFIER, "NativeAudioPlugin")?;
            }
            #[cfg(target_os = "ios")]
            {
                let _ = _api.register_ios_plugin(init_plugin_native_audio)?;
            }
            Ok(())
        })
        .build()
}
