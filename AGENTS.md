# Repository Agent Rules

## Git Workflow
- Do **not** open pull requests by default — the connected GitHub account is a contributor/owner of this repository.
- Commit and push changes directly to `master` unless explicitly asked to create a branch or pull request.

## Releases
- Suffix every release asset filename with the version tag (`vX.Y.Z`): `aerodrop-setup-windows-vX.Y.Z.exe`, `aerodrop-windows-portable-vX.Y.Z.exe`, `aero-bench-windows-vX.Y.Z.exe`, `aerodrop-linux-vX.Y.Z`, `aero-bench-linux-vX.Y.Z`, `aerodrop-android-vX.Y.Z.apk`, and `SHA256SUMS-vX.Y.Z.txt`.
- Do **not** build release executables or APKs locally (`.exe`, Linux binaries, or `.apk` via `cargo build --release` / `--profile dist` or `gradle :app:assemble*`). Always use GitHub Actions (`.github/workflows/release.yml`) for Windows, Linux, and Android builds.
