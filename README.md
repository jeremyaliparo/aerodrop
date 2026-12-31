# AeroDrop

Fast LAN file transfer between Android and Windows: TLS 1.3 (rustls + ring)
over TCP, per-device self-signed identity, receiver pins the sender's
certificate fingerprint. Rust core (`aerodrop-core`) owns the data path;
path safety (Windows rules) and never-overwrite naming are built in.

## Protocol (v3)

One control TLS connection plus K striped data connections (`K` default 4).
Devices must be **paired** before any transfer: the receiver shows a QR/pair
token (`aerodrop://<ip>:<port>?fp=…&t=…&id=…&n=…`), the sender presents it in
`Hello`, the receiver mints a per-device auth token, stores `{device_id,
server_fp, auth, last_addr}` in `trusted.json`, rotates the pair token, and
replies `Paired`. Established senders authenticate with their stored token;
everyone else gets `Done{false,"unauthorized"}` (and `false,"busy"` while a
transfer is active). Offers need a UI accept (60 s timeout = decline).

Sender sends `Offer` (entries + block size, 1 MiB default); each data
connection opens with `Attach{token}`, then carries addressed blocks
`{block_idx, len}` pulled by K workers in canonical order. Sender
BLAKE3-hashes each block as it reads it and sends all hashes in `Complete`;
receiver hashes each received block and requires full coverage — every block
exactly once with matching hash — before renaming `<final>.aerodrop-part`
files to their final names in `downloads/`. Failures delete the `.part`
files. Discovery is mDNS (`_aerodrop._tcp`, TXT: id/name/fp/ver); trusted
peers are also reached via their last known address.

## Build

```
cargo build --release -p aerodrop-bench
cargo build --release -p aerodrop-desktop
cargo test --workspace
```

## Desktop app (Windows)

```
cargo run --release -p aerodrop-desktop
```

State lives in `%APPDATA%\aerodrop` (identity, `trusted.json`); received
files go to your Downloads folder: `%USERPROFILE%\Downloads\aerodrop`.
Override the config location with `--config-dir <dir>`. Listening on
`0.0.0.0:47820` — allow
AeroDrop through the Windows Firewall prompt on first run (private network).
Pair by scanning the QR code shown in the app. Hidden flags:
`--print-pairing-uri` (print `pairing_uri=<uri>` to stdout, keep running) and
`--screenshot <png>` (render, capture a PNG after ~1.2 s, exit).

## Android FFI (slice 5a)

`crates/ffi` (`aerodrop-ffi`, UniFFI 0.33) exposes the core service to Kotlin:
`FfiService` (start/pair/send/respond/trusted/peers/shutdown), event and
receive-target callback interfaces, fd-based `send_items` on unix. Generated
Kotlin bindings live in
`android/app/src/main/java/com/aerodrop/ffi/generated/uniffi/aerodrop_ffi/aerodrop_ffi.kt`
(package `uniffi.aerodrop_ffi`); regenerate after changing `crates/ffi/src/lib.rs`:

```
cargo build --release -p aerodrop-ffi
cargo run -p aerodrop-ffi --bin uniffi-bindgen -- generate --library target\release\aerodrop_ffi.dll --language kotlin --out-dir android\app\src\main\java\com\aerodrop\ffi\generated
```

(On Android the cdylib is `libaerodrop_ffi.so` for each ABI via cargo-ndk —
slice 5b.)

## Bench / usage

Timing is wall-clock around the transfer call (handshake included on
`send`/`selftest`; `serve` times from Accept, i.e. the data phase only).
Rates are decimal MB/s (bytes/1e6/s). `serve` prints `fingerprint=`,
`token=` (current pair token) and `addr=` lines, takes one transfer, exits.

```
target\release\aero-bench.exe selftest                     # 512 MiB, K=4 (pairs in-process)
target\release\aero-bench.exe selftest --sweep             # 256 MiB at K=1,2,4,8
target\release\aero-bench.exe serve --identity-dir C:\id --dest C:\inbox [--discard]
target\release\aero-bench.exe pair --uri <aerodrop://...> --identity-dir C:\bench-id   # pair only, prints paired=<device_id>
target\release\aero-bench.exe send --addr <ip:47820> --fp <hex> --token <hex> --file C:\path\file.txt
target\release\aero-bench.exe send --addr <ip:47820> --fp <hex> --token <hex> --bytes 536870912 --streams 8
```

`send --token` pairs first (using its own ephemeral identity), then sends
with the minted auth. `selftest` uses an in-memory source and null sink,
separating the protocol ceiling (incl. BLAKE3 hashing) from disk.
