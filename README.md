# aerodrop

Fast, encrypted LAN file transfer between Windows, Linux, and Android.

## Features

- **Hyper-Drop v4 protocol** — 24 striped TCP streams (1 MiB blocks), inline fast-path for transfers ≤ 2 MiB, and adaptive LZ4 compression (backward-compatible with v3).
- **Security & integrity** — TLS 1.3 (`rustls`), per-device self-signed certs, QR-code pairing with fingerprint pinning, per-block BLAKE3 verification, safe path sanitization, and never-overwrite naming.
- **Native clients, shared Rust core** — Windows & Linux GPUI desktop app and Android Jetpack Compose app connected via UniFFI.
- **LAN ergonomics** — mDNS discovery (`_aerodrop._tcp`), on-demand device refresh with TLS-pinned online/offline checks, clean transfer cancel (no leftover partial files), per-device auto-accept, custom device names, and Android share-sheet sending.

## Quick Start

1. Download `aerodrop-windows-vX.Y.Z.exe`, `aerodrop-linux-vX.Y.Z`, and/or `aerodrop-android-vX.Y.Z.apk` from [Releases](https://github.com/jeremyaliparo/aerodrop/releases) (checksums in `SHA256SUMS-vX.Y.Z.txt`).
2. Run `aerodrop` on desktop and allow TCP port `47820` on your local network.
3. Open the Android app on the same Wi-Fi/LAN and scan the desktop QR code to pair.

Received files are saved to `Downloads/aerodrop`.

## Workspace Layout

| Path | Description |
| --- | --- |
| `crates/core` | `aerodrop-core` — Hyper-Drop v4 protocol, TLS 1.3, mDNS, trust store, and transfer engine |
| `crates/desktop` | `aerodrop-desktop` — Windows GPUI desktop app (`aerodrop`) |
| `crates/ffi` | `aerodrop-ffi` — UniFFI 0.33 bindings for Kotlin/Android |
| `crates/bench` | `aerodrop-bench` — loopback and LAN benchmark CLI (`aero-bench`) |
| `android/` | Kotlin + Jetpack Compose Android app (`com.aerodrop.app`) |

## Building from Source

### Rust

Cargo writes build outputs to the shared out-of-repo cache `../.cargo-target` (configured in `.cargo/config.toml`).

```bash
cargo test --workspace
cargo build --release -p aerodrop-desktop -p aerodrop-bench
```

Use `--profile dist` (thin LTO, 1 CGU) for minimum-size release binaries.

### Android

Prerequisites: JDK 21, Gradle `8.14.3` (no wrapper committed), Android SDK (`platforms;android-36`, `build-tools;36.0.0`, `ndk;28.x`), and Rust `aarch64-linux-android` + `cargo-ndk` 4.x.

```bash
gradle -p android :app:testDebugUnitTest
gradle -p android :app:assembleRelease
```

`buildRustLib` runs `cargo ndk` automatically before `preBuild`. Set `CARGO_PROFILE=dist` for minimum-size `.so` builds.

After changing `crates/ffi/src/lib.rs`, regenerate Kotlin bindings:

```bash
cargo build --release -p aerodrop-ffi
cargo run -p aerodrop-ffi --bin uniffi-bindgen -- generate \
  --library ../.cargo-target/release/libaerodrop_ffi.so \
  --language kotlin \
  --out-dir android/app/src/main/java/com/aerodrop/ffi/generated
```

*(On Windows, pass `..\.cargo-target\release\aerodrop_ffi.dll`.)*

## Benchmark CLI (`aero-bench`)

```bash
aero-bench selftest                                   # in-memory loopback benchmark
aero-bench serve --identity-dir ./id --dest ./inbox   # receive one transfer
aero-bench pair --uri <aerodrop://...> --identity-dir ./bench-id
aero-bench send --as ./bench-id --file ./path/to/file # send as a paired device
```

## Releases & Fast CI Builds

- **Release-only builds** ([`.github/workflows/release.yml`](.github/workflows/release.yml)) run **only when a GitHub Release is published** (or manually via `workflow_dispatch`). Normal commits, pushes, and PRs run **zero** builds.
- Published release assets (6 files, suffixed with the release version tag):
  - `aerodrop-windows-vX.Y.Z.exe`
  - `aero-bench-windows-vX.Y.Z.exe`
  - `aerodrop-linux-vX.Y.Z`
  - `aero-bench-linux-vX.Y.Z`
  - `aerodrop-android-vX.Y.Z.apk`
  - `SHA256SUMS-vX.Y.Z.txt`
- **Build speed optimizations:** fast `--release` profile by default (16 codegen units; opt into slower `--profile dist` via `workflow_dispatch` input `use_dist_profile`), `CARGO_INCREMENTAL=0`, Windows Defender exclusions + `/DEBUG:NONE` on MSVC, `clang` + `mold` linker on Linux, `Swatinem/rust-cache@v2` with shared keys, and cached Android SDK/NDK components.
- **Drop-in faster runners:** set optional repository variables `LINUX_RUNNER` and/or `WINDOWS_RUNNER` (e.g., Blacksmith, WarpBuild, Depot, GitHub Larger Runners, or a self-hosted runner label) — or pass them as `workflow_dispatch` inputs — without editing the workflow YAML.
- **Optional Android signing:** set repository secrets `ANDROID_KEYSTORE_BASE64`, `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS`, and `ANDROID_KEY_PASSWORD` to sign release APKs with your keystore (otherwise falls back to debug signing).
