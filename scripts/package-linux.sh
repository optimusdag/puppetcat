#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 PuppetCat contributors

# Builds a local, self-contained PuppetCat for this Linux machine's own
# architecture: a folder (and a .tar.gz of it) holding the window, the MCP
# server, the FFmpeg runtime libraries they load from lib/ beside them, a
# desktop entry and an icon. This is the Linux half of
# .github/workflows/build-app.yml, adapted to run on a developer's machine.
#
#   scripts/package-linux.sh             build and stage
#   INSTALL=1 scripts/package-linux.sh   ...and install for this user
#   PROFILE=app scripts/package-linux.sh build what CI ships (fat LTO)
#
# FFmpeg is BtbN's 8.1 shared build, not the distribution's, the same one CI
# uses: the libraries travel with the binary, so it keeps running when the
# system's FFmpeg moves on (and on distributions whose FFmpeg is older than
# the 7 the engine needs). It and sherpa-onnx's static libraries are fetched
# once into vendor/, which git ignores.
#
# Immutable systems (SteamOS, Fedora Atomic, ...) have no compiler on the
# host. Build inside a distrobox: `distrobox create -n puppetcat-dev -i
# ubuntu:22.04` and install the packages listed below, then run this
# script from inside it (`distrobox enter puppetcat-dev -- scripts/package-linux.sh`).
# When this script finds no cargo but finds that box, it re-runs itself there.
# The result runs on the host: everything but glibc and the desktop's own
# libraries (GTK, fontconfig, Vulkan, ALSA, xkbcommon) is in the folder.
#
# Packages, Arch: base-devel rustup cmake clang pkgconf fontconfig freetype2
#   gtk3 alsa-lib libxkbcommon vulkan-headers vulkan-icd-loader
# Packages, Debian/Ubuntu: build-essential cmake clang libclang-dev
#   pkg-config libfontconfig1-dev libfreetype6-dev libxkbcommon-dev
#   libgl1-mesa-dev libgtk-3-dev libasound2-dev
set -euo pipefail

cd "$(dirname "$0")/.."
root=$PWD

# rustup's default home, shared between the host and any distrobox.
[ -d "$HOME/.cargo/bin" ] && PATH="$HOME/.cargo/bin:$PATH"

# A build needs cargo *and* a C/C++ toolchain (whisper.cpp, Skia's glue).
# On an immutable host, cargo can be visible through the shared home while
# the compiler only exists in the box - so the box is chosen on the
# toolchain, not on cargo alone.
if [ "${SKIP_BUILD:-0}" != 1 ] \
  && ! { command -v cargo && command -v cc && command -v cmake; } >/dev/null; then
  box=${PUPPETCAT_BOX:-puppetcat-dev}
  if [ -z "${CONTAINER_ID:-}" ] && command -v distrobox >/dev/null \
    && distrobox list 2>/dev/null | grep -qw "$box"; then
    echo "No build toolchain on the host: building inside the $box distrobox"
    # The host's own install step runs after, outside the box, so the
    # desktop entry lands where the host's launcher looks.
    # Passed explicitly: what distrobox forwards from the host environment
    # is its own choice.
    distrobox enter "$box" -- env INSTALL=0 PROFILE="${PROFILE:-local}" \
      "$root/scripts/package-linux.sh"
    if [ "${INSTALL:-0}" = 1 ]; then
      exec env SKIP_BUILD=1 INSTALL=1 "$root/scripts/package-linux.sh"
    fi
    exit 0
  fi
  echo "package-linux.sh: cargo, cc and cmake are needed (and no $box distrobox was found)" >&2
  exit 1
fi

arch=$(uname -m)
case "$arch" in
  x86_64) ffmpeg_arch=linux64; sherpa_arch=linux-x64 ;;
  aarch64) ffmpeg_arch=linuxarm64; sherpa_arch=linux-aarch64 ;;
  *)
    echo "package-linux.sh: unsupported architecture $arch" >&2
    exit 1
    ;;
esac

version=$(sed -n 's/^version = "\(.*\)"/\1/p' engine/Cargo.toml | head -1)
name="PuppetCat-${version}-linux-${arch}"
stage="$root/$name"

if [ "${SKIP_BUILD:-0}" != 1 ]; then
  echo "Packaging PuppetCat $version for Linux ($arch)"

  vendor="$root/vendor"
  mkdir -p "$vendor"

  ffmpeg_version=8.1
  ffmpeg_dir="$vendor/ffmpeg-$ffmpeg_version-$ffmpeg_arch"
  if [ ! -d "$ffmpeg_dir/lib" ]; then
    echo "Fetching FFmpeg $ffmpeg_version (BtbN, shared)..."
    url="https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-n$ffmpeg_version-latest-$ffmpeg_arch-gpl-shared-$ffmpeg_version.tar.xz"
    tmp=$(mktemp -d)
    curl -fsSL --retry 5 --retry-all-errors -o "$tmp/ffmpeg.tar.xz" "$url"
    mkdir -p "$ffmpeg_dir"
    tar -xf "$tmp/ffmpeg.tar.xz" -C "$ffmpeg_dir" --strip-components=1
    rm -rf "$tmp"
  fi

  # The version the lockfile resolved, so a bump cannot desynchronise.
  sherpa_version=$(grep -A1 'name = "sherpa-onnx-sys"' engine/Cargo.lock | sed -n 's/^version = "\(.*\)"/\1/p')
  sherpa_stem="sherpa-onnx-v$sherpa_version-$sherpa_arch-static-lib"
  if [ ! -d "$vendor/$sherpa_stem/lib" ]; then
    echo "Fetching sherpa-onnx $sherpa_version (static)..."
    tmp=$(mktemp -d)
    curl -fsSL --retry 5 --retry-all-errors -o "$tmp/sherpa.tar.bz2" \
      "https://github.com/k2-fsa/sherpa-onnx/releases/download/v$sherpa_version/$sherpa_stem.tar.bz2"
    tar -xjf "$tmp/sherpa.tar.bz2" -C "$vendor"
    rm -rf "$tmp"
  fi

  export FFMPEG_DIR="$ffmpeg_dir"
  export LD_LIBRARY_PATH="$ffmpeg_dir/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
  export SHERPA_ONNX_LIB_DIR="$vendor/$sherpa_stem/lib"
  # A portable baseline for whisper.cpp's kernels rather than this CPU's.
  export GGML_NATIVE=OFF
  # The binaries find FFmpeg in lib/ beside them. DT_RPATH rather than
  # DT_RUNPATH, because only RPATH is consulted for libavformat's own load
  # of libavcodec (see build-app.yml).
  export RUSTFLAGS='-C link-arg=-Wl,-rpath,$ORIGIN/lib -C link-arg=-Wl,--disable-new-dtags'

  # `local` (thin LTO, 16 codegen units) by default; PROFILE=app is what CI
  # ships.
  profile=${PROFILE:-local}
  echo "Building the window (profile: $profile)..."
  (cd engine && cargo build --profile "$profile" -p puppetcat)
  # Release, not app: app aborts on panic and the server relies on unwinding.
  echo "Building the MCP server (profile: release)..."
  (cd engine && cargo build --release -p puppetcat-agent --bin puppetcat-agent-mcp)

  rm -rf "$stage"
  mkdir -p "$stage/lib"
  cp "engine/target/$profile/puppetcat" "$stage/puppetcat"
  cp "engine/target/release/puppetcat-agent-mcp" "$stage/puppetcat-agent-mcp"
  cp -a "$ffmpeg_dir"/lib/*.so* "$stage/lib/"
  cp assets/icons/puppetcat_logo_256.png "$stage/puppetcat.png"
  cat > "$stage/puppetcat.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=PuppetCat
Comment=Video editor
Exec=puppetcat
Icon=puppetcat
Categories=AudioVideo;Video;
Terminal=false
StartupWMClass=puppetcat
DESKTOP
  cp LICENSE THIRD_PARTY_NOTICES.md "$stage/"

  # Every library must resolve from the folder or from the system's own.
  for bin in puppetcat puppetcat-agent-mcp; do
    if env -u LD_LIBRARY_PATH ldd "$stage/$bin" | grep -i 'not found'; then
      echo "package-linux.sh: $bin does not resolve every library" >&2
      exit 1
    fi
  done

  tar -czf "$name.tar.gz" "$name"
  echo "Built $name/ and $name.tar.gz"
fi

if [ "${INSTALL:-0}" = 1 ]; then
  # Per user, nothing outside $HOME: works on read-only system images.
  data=${XDG_DATA_HOME:-$HOME/.local/share}
  dest="$data/puppetcat"
  rm -rf "$dest"
  cp -a "$stage" "$dest"
  mkdir -p "$HOME/.local/bin" "$data/applications" "$data/icons/hicolor/256x256/apps"
  ln -sf "$dest/puppetcat" "$HOME/.local/bin/puppetcat"
  ln -sf "$dest/puppetcat-agent-mcp" "$HOME/.local/bin/puppetcat-agent-mcp"
  cp "$dest/puppetcat.png" "$data/icons/hicolor/256x256/apps/puppetcat.png"
  sed "s|^Exec=.*|Exec=$dest/puppetcat|" "$dest/puppetcat.desktop" \
    > "$data/applications/puppetcat.desktop"
  command -v update-desktop-database >/dev/null && update-desktop-database "$data/applications" || true
  echo "Installed to $dest"
  echo "MCP server: $dest/puppetcat-agent-mcp"
fi
