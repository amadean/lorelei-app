# Building on this host (Oracle ARM64, Ubuntu 24.04)

Notes from building on an ARM64 Linux server; everything below was proven there.

- Rust 1.98.1 (rustup), Node 24, pnpm 10. Tauri CLI 2.13 via `pnpm tauri` (prebuilt arm64).
- apt on this box: `ubuntu.sources` has no `Architectures:` line while amd64 is a foreign arch. Install packages with
  `sudo -n apt-get -o Dir::Etc::sourcelist=docs/apt-arm64.sources -o Dir::Etc::sourceparts=/dev/null -o APT::Architectures::=arm64 install -y <pkgs>`
- Linux bundle: `CARGO_BUILD_JOBS=3 pnpm tauri build --bundles deb,appimage`. A cold build takes about 5 min; an assets-only rebuild about 1 min. The AppImage needs `~/.cache/tauri/linuxdeploy-aarch64.AppImage` pre-seeded (already present).
- Run headless: `Xvfb :97 -screen 0 1280x900x24 &` plus `DISPLAY=:97 WEBKIT_DISABLE_COMPOSITING_MODE=1 WEBKIT_DISABLE_DMABUF_RENDERER=1 WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS=1 LIBGL_ALWAYS_SOFTWARE=1`. The window maps after about 25-30 s. Screenshot with `import -window root shot.png`. There is a helper at `scripts/run-xvfb.sh`.
- Android: `ANDROID_HOME=$HOME/android-sdk NDK_HOME=$HOME/android-sdk/ndk/29.0.14206865`, Rust target `aarch64-linux-android`, `pnpm tauri android build --apk --target aarch64`. With the plugin it takes about 5 min (touch-only 42 s). The NDK's x86_64 clang runs through qemu-user-static and works. minSdk 26 (required by native-audio). The vendored plugin uses compileSdk 37.
- No KVM here, so there is no Android emulator. Android checks are build plus manifest plus unit tests. The owner installs on a real phone.
- Shared build cache: `export CARGO_TARGET_DIR=$HOME/.cache/lorelei-cargo-target` in every worktree, so builders don't each keep a 3 GB `target/`. Only one heavy cargo build runs at a time: wrap builds in `flock $HOME/.cache/lorelei-cargo.lock cargo ...`.
- Disk: about 36 GB free. Keep `target/` dirs shared via `CARGO_TARGET_DIR` when sensible. Do not leave duplicate multi-GB build trees around.
