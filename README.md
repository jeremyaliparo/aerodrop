<div align="center">

<img src="crates/desktop/assets/aerodrop_brand_128.png" alt="aerodrop" width="72" height="72" />

# aerodrop

**Fast, encrypted LAN file transfer across Windows, Linux, and Android.**

[![Release](https://img.shields.io/github/v/release/jeremyaliparo/aerodrop?style=flat-square&color=1f6feb)](https://github.com/jeremyaliparo/aerodrop/releases)
![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20Linux%20%7C%20Android%208%2B-30363d?style=flat-square)
![Protocol](https://img.shields.io/badge/protocol-Hyper--Drop%20v4%20%C2%B7%20TLS%201.3-0969da?style=flat-square)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue?style=flat-square)](LICENSE)

[Quick Start](#quick-start) · [Features](#features) · [Architecture](#architecture) · [Building](#building-from-source) · [Benchmark](#benchmark-cli) · [Releases](#releases) · [License](#license)

</div>

## Features

- **Hyper-Drop v4 protocol:** Stripes large transfers across **24 parallel TCP streams** (`1 MiB` blocks), uses a single-connection **inline fast-path** for transfers `≤ 2 MiB`, applies **adaptive per-block LZ4 compression** (with extension fast-skip and entropy probing), supports **resumable multi-GB transfers** (`≥ 16 MiB` staged with BLAKE3 block verification, 24h TTL, and automatic cleanup on cancel or completion), and remains backward-compatible with v3 peers.
- **Zero-pairing nearby transfers:** Devices on the same Wi-Fi/LAN appear automatically via mDNS (`_aerodrop._tcp`) and can receive files, folders, and text immediately with zero QR scanning. Transfers stay encrypted over **TLS 1.3** pinned to the peer's SHA-256 certificate fingerprint, show a symmetric **4-digit verification code** on both screens, and always require explicit Accept. Checking **Trust & pair** on Accept permanently pairs both devices over the existing session.
- **AirDrop-style visibility modes:** Cycle between **Everyone** (default, always asks before accepting unpaired sends), **10 min** (auto-reverts to Paired only after 10 minutes), and **Paired only** (rejects unpaired connections before reading any offer) right from the Devices header or Settings.
- **Security & integrity:** Enforces **TLS 1.3** (`rustls` + `ring`) with per-device self-signed certificates, **QR-code pairing** or one-click Trust-on-Accept with SHA-256 fingerprint pinning and token rotation, **per-block BLAKE3** verification before committing files, cross-platform path sanitization, and never-overwrite naming (`file (1).ext`).
- **Native clients, shared Rust core:** A single `aerodrop-core` engine powers a GPU-accelerated **Windows & Linux** desktop app (GPUI) and a native **Android** Jetpack Compose app bridged via UniFFI 0.33.
- **LAN-first workflow:** Zero-config **mDNS discovery** (`_aerodrop._tcp`) with last-known-address fallback, **direct drag-and-drop onto device cards** on desktop, **desktop URI pairing** (paste `aerodrop://` URIs in the Pair modal or via `Ctrl+V`), **clipboard screenshot paste** on desktop (zero temp files), **VPN and cross-subnet support** (Tailscale, WireGuard, per-peer manual `IP:port`, and a Settings network interface selector for QR/mDNS), **per-device receive folders & auto-copy text** (with sensitive clipboard/private-key guard), **pre-flight disk space & executable checks** with **Accept to...** on desktop, **Do Not Disturb**, **concurrent multi-peer transfers** (up to 2 concurrent incoming peers with a queued offer badge on desktop and Android), on-demand device refresh with TLS-pinned reachability checks, folder transfers on desktop, **instant text and link drop** (desktop `Ctrl+V` / `+ Text` and Android Share Sheet with one-click Copy and Open URL), **custom receive folder & auto-organize** (`Flat`, `By device`, `By date`), **persistent transfer history** (last 100 entries with Re-send), **single-instance forwarding** (`--send <paths...>`, `--minimized`), **rich system tray** (visibility modes, DND, Send Clipboard, Web Drop toggle, live progress/cancel) & background receive, native OS notifications, optional **start-at-login**, right-click **"Send with aerodrop"** integration, **Android Share Sheet & Direct Share targets**, **Android Quick Settings tile**, interactive notification actions (**Accept & Trust**, **Copy**, **Open Link**), per-device auto-accept, custom device names, light/dark themes, and clean cancellation with no leftover partial files.
- **Built-in updates:** Desktop (Windows and Linux) and Android check GitHub Releases in the background over HTTPS (throttled to every 12 hours, with an opt-out toggle for strictly LAN-only use), verify every download against `SHA256SUMS-vX.Y.Z.txt`, and prompt before installing without interrupting active transfers. `aero-bench` supports manual updates via `aero-bench update` (`--check` to check only).
- **Guest Web Drop v2:** Temporary LAN HTTP/1.1 server (zero external web dependencies) protected by a 128-bit CSPRNG URL token embedded in a QR code. Supports **streaming zero-RAM Download All (.zip)**, **HTTP Range (`206`) & opt-in inline media preview/streaming**, **two-way live scratchpad notes (SSE)**, **one-time burn after download**, optional **4-digit PIN gate**, configurable idle timeout (`5 min`, `15 min`, `1 hour`, or none), upload progress bars, text/link uploads, strict `Content-Disposition: attachment` defaults, and CSP protection.

## Quick Start

1. **Download** the binaries for your devices from [GitHub Releases](https://github.com/jeremyaliparo/aerodrop/releases) (optional checksums in `SHA256SUMS-vX.Y.Z.txt`):
   - **Windows (`x86_64`):** `aerodrop-setup-windows-vX.Y.Z.exe` (official per-user installer with optional tray autostart and right-click menu) or `aerodrop-windows-portable-vX.Y.Z.exe` (portable standalone executable)
   - **Linux (`x86_64`):** `aerodrop-linux-vX.Y.Z` (`chmod +x` before running)
   - **Android 8.0+ (`arm64-v8a`):** `aerodrop-android-vX.Y.Z.apk`
2. **Launch desktop:** Run `aerodrop` on Windows or Linux and allow local network access on **TCP port `47820`** (plus **UDP `5353`** for mDNS discovery).
3. **Send immediately (or pair once):** On the same Wi-Fi/LAN, devices appear automatically under **Nearby on Wi-Fi** so you can send files or text right away (drag files directly onto any device card on desktop, or share from Android). Optionally check **Trust & pair** when accepting, or scan the QR code to pair permanently for auto-accept and **Paired only** mode.

> **Default receive folder:** `Downloads/aerodrop` on Windows and Linux; `Download/aerodrop` (via MediaStore) on Android.

## Architecture

`aerodrop-core` owns transport, TLS 1.3 identity/trust, mDNS discovery, and the Hyper-Drop transfer engine. Desktop links it directly, while Android calls it over UniFFI.

| Path | Crate / Module | Description |
| --- | --- | --- |
| [`crates/core`](crates/core) | `aerodrop-core` | Hyper-Drop v4/v3 protocol, TLS 1.3, mDNS, trust store, and transfer engine |
| [`crates/desktop`](crates/desktop) | `aerodrop-desktop` | Windows & Linux GPUI desktop app (`aerodrop`) |
| [`crates/ffi`](crates/ffi) | `aerodrop-ffi` | UniFFI 0.33 bindings for Kotlin/Android |
| [`crates/bench`](crates/bench) | `aerodrop-bench` | Loopback and LAN benchmark CLI (`aero-bench`) |
| [`android/`](android) | `com.aerodrop.app` | Kotlin + Jetpack Compose Android app (Android 8.0+, `arm64-v8a`) |

## Building from Source

Cargo writes build outputs to the shared out-of-repo target directory `../.cargo-target` (configured in [`.cargo/config.toml`](.cargo/config.toml)).

### Rust (Desktop & Benchmark CLI)

```bash
cargo test --workspace
cargo build --release -p aerodrop-desktop -p aerodrop-bench
```

Use `--profile dist` (thin LTO, 1 CGU) instead of `--release` for minimum-size binaries.

<details>
<summary>Linux build dependencies (Debian / Ubuntu)</summary>

```bash
sudo apt-get install -y --no-install-recommends \
  pkg-config \
  libwayland-dev \
  libxkbcommon-dev \
  libxkbcommon-x11-dev \
  libxcb1-dev \
  libxcb-shape0-dev \
  libxcb-xfixes0-dev \
  libfontconfig1-dev \
  libvulkan-dev
```

</details>

### Android

**Prerequisites:** JDK 21, Gradle `8.14.3` (no wrapper committed), Android SDK (`platforms;android-36`, `build-tools;36.0.0`, `ndk;28.x`), Rust target `aarch64-linux-android`, and `cargo-ndk` 4.x.

```bash
gradle -p android :app:testDebugUnitTest
gradle -p android :app:assembleRelease
```

`buildRustLib` runs `cargo ndk` automatically before `preBuild`. Set `CARGO_PROFILE=dist` for minimum-size `.so` builds.

<details>
<summary>Regenerating UniFFI Kotlin bindings (after changing <code>crates/ffi/src/lib.rs</code>)</summary>

```bash
cargo build --release -p aerodrop-ffi
cargo run -p aerodrop-ffi --features bindgen --bin uniffi-bindgen -- generate \
  --library ../.cargo-target/release/libaerodrop_ffi.so \
  --language kotlin \
  --out-dir android/app/src/main/java/com/aerodrop/ffi/generated
```

*(On Windows, pass `..\.cargo-target\release\aerodrop_ffi.dll`.)*

</details>

## Benchmark CLI

`aero-bench` measures loopback and LAN transfer throughput using the same `aerodrop-core` engine:

```bash
# In-memory loopback benchmark (add --incompressible to skip LZ4 gains, or --sweep to test stream counts)
aero-bench selftest
aero-bench selftest --incompressible --bytes 134217728

# Accept one transfer on a receiver and print its pairing URI/token
aero-bench serve --identity-dir ./id --dest ./inbox

# Pair once and send files as a trusted device
aero-bench pair --uri "aerodrop://..." --identity-dir ./bench-id
aero-bench send --as ./bench-id --file ./path/to/file

# Check for or install an update from GitHub Releases
aero-bench update --check
aero-bench update
```

## Releases

Release builds ([`.github/workflows/release.yml`](.github/workflows/release.yml)) run **only when a GitHub Release is published** (or manually via `workflow_dispatch`). Regular commits, pushes, and PRs trigger **zero** CI builds.

| Platform | Assets (version-suffixed with `vX.Y.Z`) |
| --- | --- |
| Windows (`x86_64`) | `aerodrop-setup-windows-vX.Y.Z.exe`, `aerodrop-windows-portable-vX.Y.Z.exe`, `aero-bench-windows-vX.Y.Z.exe` |
| Linux (`x86_64`) | `aerodrop-linux-vX.Y.Z`, `aero-bench-linux-vX.Y.Z` |
| Android (`arm64-v8a`) | `aerodrop-android-vX.Y.Z.apk` |
| Checksums | `SHA256SUMS-vX.Y.Z.txt` |

- **Build speed & size optimizations:** Published releases default to `--profile dist` (thin LTO, 1 CGU; uncheck `use_dist_profile` on `workflow_dispatch` for faster `--release`), `CARGO_INCREMENTAL=0`, Windows Defender exclusions + `/DEBUG:NONE` on MSVC, `clang` + `mold` on Linux, `Swatinem/rust-cache@v2` with shared keys, and cached Android SDK/NDK components.
- **Custom runners:** Set optional repository variables `LINUX_RUNNER` and/or `WINDOWS_RUNNER` (or pass them via `workflow_dispatch`) without editing the workflow YAML.
- **Android release signing:** Set optional repository secrets `ANDROID_KEYSTORE_BASE64`, `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS`, and `ANDROID_KEY_PASSWORD` to sign release APKs with your keystore (falls back to debug signing when unset). A persistent keystore is required for Android in-place auto-updates across releases.

## License

Copyright (C) 2026-2027 Jeremy Aliparo.

`aerodrop` is licensed under the [GNU General Public License v3.0 or later](LICENSE) (`GPL-3.0-or-later`). See [NOTICE](NOTICE) for copyright and warranty notices and [THIRD_PARTY_LICENSES.txt](THIRD_PARTY_LICENSES.txt) for full third-party attributions (bundled in the Windows installer, via `aerodrop --license` / `aero-bench license`, in Desktop/Android Settings under **Licenses & copyright**, and inside Android APK `assets/legal/`).

Both desktop and Android builds use 100% open-source GPLv3-compatible dependencies, including offline **CameraX + ZXing-C++** QR scanning on Android with no Google Play Services dependency.
