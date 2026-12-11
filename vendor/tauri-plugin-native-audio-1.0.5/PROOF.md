# Proof — native playback queue (1.1.0-lorelei)

Host: Oracle ARM64, 4 cores, no KVM → **no Android emulator**. Everything below is build-, unit-
and artifact-level proof. A real phone run is still required (checklist at the end).

## 1. Rust crate tests (`cargo test`)

```
cd vendor/tauri-plugin-native-audio-1.0.5
CARGO_TARGET_DIR=$HOME/.cache/lorelei-cargo-target CARGO_BUILD_JOBS=3 \
  flock $HOME/.cache/lorelei-cargo.lock cargo test --manifest-path vendor/tauri-plugin-native-audio-1.0.5/Cargo.toml
running 3 tests
test commands::tests::every_queue_command_reports_unsupported_on_desktop ... ok
test commands::tests::queue_item_input_accepts_camel_case_from_the_guest_js ... ok
test commands::tests::queue_item_input_tolerates_missing_optional_fields ... ok
test result: ok. 3 passed; 0 failed
```

## 2. Kotlin queue logic on the JVM (JUnit 4, plugin gradle module)

```
cd src-tauri/gen/android
ANDROID_HOME=$HOME/android-sdk ./gradlew :tauri-plugin-native-audio:testDebugUnitTest
BUILD SUCCESSFUL in 59s
vendor/.../android/build/test-results/testDebugUnitTest/TEST-app.tauri.nativeaudio.QueueModelTest.xml
  tests="13" skipped="0" failures="0" errors="0"
```

Rules covered: start-index clamping, empty queue has no cursor, append keeps the cursor,
append drops ids already queued (retried invoke), append drops blank ids, append into an empty
queue starts at 0, skipTo clamps / no-ops when empty, transition advances + reports id,
transition outside the queue is ignored, transition prefers the media id on disagreement,
ended reports the last item, clear resets.

### Deliberately broken rule (fails, then restored)

Removed the duplicate-id guard in `QueueModel.append`:

```
QueueModelTest > append_dropsIdsAlreadyQueued FAILED
    java.lang.AssertionError at QueueModelTest.kt:55
13 tests completed, 1 failed            (gradle exit=1)
```

Restored the guard → `tests="13" skipped="0" failures="0" errors="0"`, `BUILD SUCCESSFUL`.

## 3. APK build

```
ANDROID_HOME=$HOME/android-sdk NDK_HOME=$HOME/android-sdk/ndk/29.0.14206865 \
CARGO_TARGET_DIR=$HOME/.cache/lorelei-cargo-target CARGO_BUILD_JOBS=3 \
flock $HOME/.cache/lorelei-cargo.lock pnpm tauri android build --apk --target aarch64
```

| run | wall time |
| --- | --- |
| cold (all Rust deps + Kotlin) | 7m41s |
| UI-only change | 1m42s |

Artifact: `src-tauri/gen/android/app/build/outputs/apk/universal/release/app-universal-release-unsigned.apk`
— **12,714,527 bytes (12.1 MiB)**, sha256 `566ab8f3e1e930b4fd6c71f57027f789f3c5d87adeed08fde1bcd3ff67a038e2`.
The UI is embedded in `lib/arm64-v8a/liblorelei_lib.so` (asset key `/assets/native-player.js`),
and the packaged `.so` is byte-identical to the freshly compiled one.

## 4. Merged manifest + badging

`app/build/intermediates/merged_manifests/universalRelease/processUniversalReleaseManifest/AndroidManifest.xml`:

```xml
<uses-permission android:name="android.permission.FOREGROUND_SERVICE" />
<uses-permission android:name="android.permission.FOREGROUND_SERVICE_MEDIA_PLAYBACK" />
<uses-permission android:name="android.permission.POST_NOTIFICATIONS" />
<uses-permission android:name="android.permission.WAKE_LOCK" />
...
<service android:name="app.tauri.nativeaudio.NativeAudioService"
         android:enabled="true" android:exported="false"
         android:foregroundServiceType="mediaPlayback">
    <intent-filter>
        <action android:name="androidx.media3.session.MediaSessionService" />
    </intent-filter>
</service>
```

`aapt2 dump badging app-universal-release-unsigned.apk`:

```
package: name='app.lorelei.reader' versionCode='9000' versionName='0.9.0' compileSdkVersion='37'
minSdkVersion:'26'   targetSdkVersion:'37'
uses-permission: name='android.permission.FOREGROUND_SERVICE_MEDIA_PLAYBACK'
application-label:'Lorelei'
```

## 5. Dex check (`dexdump -d classes.dex`)

```
Class descriptor  : 'Lapp/tauri/nativeaudio/NativeAudioPlugin;'
      name          : 'setQueue'
      name          : 'appendToQueue'
      name          : 'skipTo'
      name          : 'getQueueState'
Class descriptor  : 'Lapp/tauri/nativeaudio/QueueModel;'
Class descriptor  : 'Lapp/tauri/nativeaudio/QueueItemArgs;'
      name: 'artist' 'artworkUrl' 'duration' 'id' 'src' 'title'   (+ getters/setters)
```

The four commands keep their names (reflective `@Command` dispatch); `@InvokeArg` fields keep
their names for Jackson; the release build obfuscates only internal classes, as before.

## 6. JS adapter probe (fake Tauri bridge, Node)

A small Node script with a fake Tauri bridge →
`adapter ok: {"calls":7,"seg":3,"ticks":4,"ended":1}` — availability flag true only with
`__TAURI_INTERNALS__` + Android UA, `set_queue` payload, duplicate-id append filtered,
skipTo/seg, speed, progress checkpoint and a single `ended` from polling.

## 7. Still needs a real phone

Install the release APK and check, in order:

1. Play a book; turn the screen off for **2 minutes** — audio keeps going and paragraphs keep
   advancing (nothing in JS runs).
2. Lock screen: title = book title, second line = chapter/author, cover art visible.
3. Notification **next** → next paragraph; **previous** → restarts the paragraph, second press →
   previous paragraph. (Not a 10 s seek.)
4. Play/pause from the notification and from a Bluetooth headset (AVRCP).
5. Set speed to 1.5×, cross 3+ paragraph boundaries — speed holds.
6. Force-stop and reopen → resumes at the right paragraph (`get_progress_checkpoint` →
   `itemId`/`itemIndex`/`currentTime`).
7. Let the book finish → one `ended` event, notification clears, no crash.
