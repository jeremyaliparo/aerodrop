# AeroDrop

Fast LAN file transfer between Android and Windows: TLS 1.3 (rustls + ring)
over TCP, per-device self-signed identity, receiver pins the sender's
certificate fingerprint. Rust core (`aerodrop-core`) owns the data path;
path safety (Windows rules) and never-overwrite naming are built in.

## Build

```
cargo build --release -p aerodrop-bench
cargo test --workspace
```

## Bench / usage

Timing is wall-clock around the transfer call, so numbers include the
TLS handshake and control frames.

```
target\release\aero-bench.exe selftest                 # loopback, 512 MiB, Memory->Null
target\release\aero-bench.exe selftest --bytes 1048576
# receiver (prints fingerprint= and addr= lines, takes one transfer):
target\release\aero-bench.exe serve --identity-dir C:\id --dest C:\inbox [--discard]
# sender (--bytes N from memory, or --file <path> from disk):
target\release\aero-bench.exe send --addr <ip:47820> --fp <hex> --name bench.bin --bytes 536870912
target\release\aero-bench.exe send --addr <ip:47820> --fp <hex> --file C:\path\file.txt
```

Rates print as MB/s (decimal, bytes/1e6/s). `selftest` separates the
protocol ceiling from disk by using in-memory source and a null sink.
