# AeroDrop

Fast LAN file transfer between Android and Windows: TLS 1.3 (rustls + ring)
over TCP, per-device self-signed identity, receiver pins the sender's
certificate fingerprint. Rust core (`aerodrop-core`) owns the data path;
path safety (Windows rules) and never-overwrite naming are built in.

## Protocol (v2)

One control TLS connection plus K striped data connections (`K` default 4).
Sender sends `Hello`/`Offer` (entries + block size, 1 MiB default), receiver
sanitizes every path up front and replies `Accept{token}` (or rejects).
Each data connection opens with `Attach{token}`, then carries addressed
blocks `{block_idx, len}`; blocks are pulled by K workers in canonical order.
Sender BLAKE3-hashes each block as it reads it and sends all hashes in
`Complete`; receiver hashes each received block and requires full coverage —
every block received exactly once with matching hash — before it renames
`<final>.aerodrop-part` files to their final names. Any failure deletes the
`.part` files and replies `Done{ok:false}`. No read-back hash pass.

## Build

```
cargo build --release -p aerodrop-bench
cargo test --workspace
```

## Bench / usage

Timing is wall-clock around the transfer call (handshake included on
`send`/`selftest`; `serve` times from Accept, i.e. the data phase only).
Rates are decimal MB/s (bytes/1e6/s).

```
target\release\aero-bench.exe selftest                     # 512 MiB, K=4, 1024 KiB blocks
target\release\aero-bench.exe selftest --sweep             # 256 MiB at K=1,2,4,8
target\release\aero-bench.exe selftest --bytes 1048576 --streams 2 --block-kib 512
# receiver (prints fingerprint= and addr= lines, takes one transfer):
target\release\aero-bench.exe serve --identity-dir C:\id --dest C:\inbox [--discard]
# sender (--bytes N from memory, or --file <path> from disk):
target\release\aero-bench.exe send --addr <ip:47820> --fp <hex> --name bench.bin --bytes 536870912
target\release\aero-bench.exe send --addr <ip:47820> --fp <hex> --file C:\path\file.txt --streams 8
```

`selftest` uses an in-memory source and null sink, separating the protocol
ceiling (incl. BLAKE3 hashing) from disk.
