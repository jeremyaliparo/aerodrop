#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

# 1. Prepare ~/.bashrc for non-interactive shells and idempotent exports.
if [ -f "$HOME/.bashrc" ]; then
  sed -i '/case \$- in/,/esac/d' "$HOME/.bashrc" 2>/dev/null || true
else
  touch "$HOME/.bashrc"
fi

ensure_bashrc_line() {
  local line="$1"
  grep -qxF "$line" "$HOME/.bashrc" || echo "$line" >> "$HOME/.bashrc"
}

# 2. Linux system libraries required by aerodrop-desktop (GPUI Wayland/X11 + rfd).
if [ "$(uname -s)" = "Linux" ] && command -v apt-get >/dev/null 2>&1; then
  if ! command -v pkg-config >/dev/null 2>&1 || ! pkg-config --exists wayland-client xkbcommon xcb fontconfig vulkan 2>/dev/null; then
    sudo DEBIAN_FRONTEND=noninteractive apt-get update -qq
    sudo DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      pkg-config \
      libwayland-dev \
      libxkbcommon-dev \
      libxkbcommon-x11-dev \
      libxcb1-dev \
      libxcb-shape0-dev \
      libxcb-xfixes0-dev \
      libfontconfig1-dev \
      libvulkan-dev
  fi
fi

# 3. Rust toolchain, aarch64-linux-android target, and cargo-ndk v4.1.2.
CARGO_BIN_DIR="${CARGO_HOME:-$HOME/.cargo}/bin"
export PATH="$CARGO_BIN_DIR:$PATH"
if ! command -v cargo >/dev/null 2>&1; then
  curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
fi
ensure_bashrc_line 'export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"'

if ! rustup target list --installed | grep -qx 'aarch64-linux-android'; then
  rustup target add aarch64-linux-android
fi

if ! command -v cargo-ndk >/dev/null 2>&1; then
  CARGO_NDK_VERSION="4.1.2"
  OS="$(uname -s)"
  ARCH="$(uname -m)"
  installed_cargo_ndk=0
  if [ "$OS" = "Linux" ] && { [ "$ARCH" = "x86_64" ] || [ "$ARCH" = "aarch64" ]; }; then
    mkdir -p "$CARGO_BIN_DIR"
    TARBALL_URL="https://github.com/bbqsrc/cargo-ndk/releases/download/v${CARGO_NDK_VERSION}/cargo-ndk-${ARCH}-unknown-linux-gnu-v${CARGO_NDK_VERSION}.tgz"
    if curl -sSfL "$TARBALL_URL" | tar -xzf - --strip-components=1 -C "$CARGO_BIN_DIR"; then
      installed_cargo_ndk=1
    fi
  fi
  if [ "$installed_cargo_ndk" -eq 0 ]; then
    cargo install --locked cargo-ndk --version "$CARGO_NDK_VERSION"
  fi
fi

# 4. Android SDK components (platform 36, build-tools 36.0.0, NDK 28.2.13676358).
ANDROID_SDK_ROOT="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-/opt/android-sdk}}"
NDK_VERSION="28.2.13676358"
if command -v sdkmanager >/dev/null 2>&1 && [ -d "$ANDROID_SDK_ROOT" ]; then
  missing_pkgs=()
  [ -d "$ANDROID_SDK_ROOT/platforms/android-36" ] || missing_pkgs+=("platforms;android-36")
  [ -d "$ANDROID_SDK_ROOT/build-tools/36.0.0" ] || missing_pkgs+=("build-tools;36.0.0")
  [ -d "$ANDROID_SDK_ROOT/ndk/$NDK_VERSION" ] || missing_pkgs+=("ndk;$NDK_VERSION")

  if [ "${#missing_pkgs[@]}" -gt 0 ]; then
    set +o pipefail
    yes | sdkmanager --sdk_root="$ANDROID_SDK_ROOT" --licenses >/dev/null 2>&1 || true
    set -o pipefail
    sdkmanager --sdk_root="$ANDROID_SDK_ROOT" "${missing_pkgs[@]}"
  fi

  if [ -d "$ANDROID_SDK_ROOT/ndk/$NDK_VERSION" ]; then
    export ANDROID_NDK_HOME="$ANDROID_SDK_ROOT/ndk/$NDK_VERSION"
    ensure_bashrc_line "export ANDROID_NDK_HOME=\"$ANDROID_SDK_ROOT/ndk/$NDK_VERSION\""
  fi
fi

# 5. Gradle 8.14.3 (required by AGP 8.13.0).
GRADLE_VERSION="8.14.3"
GRADLE_BASE="$HOME/.local/gradle"
GRADLE_HOME="$GRADLE_BASE/gradle-${GRADLE_VERSION}"
if [ ! -x "$GRADLE_HOME/bin/gradle" ]; then
  mkdir -p "$GRADLE_BASE"
  tmpzip="$(mktemp --suffix=.zip)"
  trap 'rm -f "$tmpzip"' EXIT
  curl -sSfL "https://services.gradle.org/distributions/gradle-${GRADLE_VERSION}-bin.zip" -o "$tmpzip"
  unzip -q -o "$tmpzip" -d "$GRADLE_BASE"
  rm -f "$tmpzip"
  trap - EXIT
fi
mkdir -p "$HOME/.local/bin"
ln -sfn "$GRADLE_HOME/bin/gradle" "$HOME/.local/bin/gradle"
export PATH="$HOME/.local/bin:$PATH"
ensure_bashrc_line 'export PATH="$HOME/.local/bin:$PATH"'

# 6. Gradle init script to route Maven Central through Google's official mirror
#    (avoids HTTP 429 rate-limiting on repo.maven.apache.org from cloud VMs).
mkdir -p "$HOME/.gradle/init.d"
cat > "$HOME/.gradle/init.d/maven-central-mirror.gradle" <<'EOF'
import org.gradle.api.artifacts.repositories.MavenArtifactRepository

gradle.settingsEvaluated { settings ->
    def mirrorUrl = "https://maven-central.storage-download.googleapis.com/maven2/"
    def rewrite = { repos ->
        repos.withType(MavenArtifactRepository).each { repo ->
            def u = repo.url?.toString()
            if (u != null && (u.startsWith("https://repo.maven.apache.org/maven2") ||
                u.startsWith("https://repo1.maven.org/maven2"))) {
                repo.setUrl(mirrorUrl)
            }
        }
    }
    rewrite(settings.pluginManagement.repositories)
    rewrite(settings.dependencyResolutionManagement.repositories)
}
EOF

# 7. Prefetch Cargo workspace dependencies.
(cd "$REPO_ROOT" && cargo fetch --locked)
