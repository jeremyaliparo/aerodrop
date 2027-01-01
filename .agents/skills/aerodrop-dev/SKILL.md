---
name: aerodrop-dev
description: Build, test, benchmark, and FFI/Android development workflows for aerodrop in Antigravity remote Linux environments.
---

# aerodrop Development Workflows (Remote Linux)

## Environment & Build Layout

- **Shared Rust target dir**: `../.cargo-target` (configured in `.cargo/config.toml`, resolves outside the repo root).
- **Android SDK & NDK**: `$ANDROID_HOME` (`/opt/android-sdk`) with `platforms;android-36`, `build-tools;36.0.0`, and `ndk;28.2.13676358` (`$ANDROID_NDK_HOME`).
- **Gradle**: Gradle 8.14.3 symlinked at `~/.local/bin/gradle` (overrides the older system Gradle 8.8). No Gradle wrapper is committed.
- **Maven Central mirror**: `~/.gradle/init.d/maven-central-mirror.gradle` redirects `repo.maven.apache.org` to Google's official mirror (`maven-central.storage-download.googleapis.com`) to avoid HTTP 429 rate-limiting on cloud VMs.
- **Gitignored build outputs** (do not commit): `../.cargo-target/`, `android/app/src/main/jniLibs/`, `android/app/build/`, `android/.gradle/`, `android/.kotlin/`.

## Rust Workspace

```bash
# Run all workspace unit tests (core, bench, ffi, desktop)
cargo test --workspace

# Build the desktop crate (headless-capable Linux compilation)
cargo build -p aerodrop-desktop

# Build and run the loopback benchmark selftest
cargo build --release -p aerodrop-bench
../.cargo-target/release/aero-bench selftest --bytes 16777216
```

## UniFFI Kotlin Bindings (Linux)

After modifying `crates/ffi/src/lib.rs`, regenerate bindings into `android/app/src/main/java/com/aerodrop/ffi/generated`:

```bash
cargo build --release -p aerodrop-ffi
cargo run -p aerodrop-ffi --features bindgen --bin uniffi-bindgen -- generate \
  --library ../.cargo-target/release/libaerodrop_ffi.so \
  --language kotlin \
  --out-dir android/app/src/main/java/com/aerodrop/ffi/generated
```

## Android FFI & App

`android/app/build.gradle.kts` includes a `buildRustLib` task (run automatically before `preBuild`) that invokes `cargo ndk` directly on Linux/macOS and preserves the Windows `rustup.exe` gnullvm invocation on Windows.

```bash
# Manual Rust FFI cross-compile for arm64-v8a
cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build --release -p aerodrop-ffi

# Run Android JVM unit tests (triggers buildRustLib automatically)
gradle -p android :app:testDebugUnitTest --console=plain

# Build debug or release APK
gradle -p android :app:assembleDebug --console=plain
gradle -p android :app:assembleRelease --console=plain
```

## Remote Linux Caveats

- `aerodrop-desktop` compiles on Linux (requires `libwayland-dev` for `rfd -> ashpd -> wayland-sys`, and `gpui_platform_linux` is configured with `default-features = false`). Windows-specific D3D11/Mica rendering, `tools/fxc.cmd`, and `.rc`/`.ico` icon embedding (`crates/desktop/build.rs`) are skipped on non-Windows targets.
- Do not commit generated artifacts under `android/app/src/main/jniLibs/` or `android/app/build/`.
