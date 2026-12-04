#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

if [[ "$EUID" == 0 ]]; then
  printf 'Build DevOS as a regular user.\n' >&2
  exit 1
fi

if [[ "$(uname -m)" != x86_64 ]]; then
  printf 'DevOS preview packaging requires an x86_64 build environment.\n' >&2
  exit 1
fi

export CARGO_TARGET_DIR="$PWD/src-tauri/target"

case "${1:-}" in
  deb|rpm)
    bun run tauri build --config '{"bundle":{"active":true}}' --bundles "$1" -- --locked
    ;;
  arch)
    command -v makepkg >/dev/null
    bun run tauri build --no-bundle -- --locked
    version=$(bun -e 'console.log((await Bun.file("package.json").json()).version)')
    [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
    stage=$(mktemp -d)
    trap 'rm -rf -- "$stage"' EXIT
    install -m 755 "$CARGO_TARGET_DIR/release/devos" "$stage/devos"
    install -m 644 src-tauri/icons/icon.png "$stage/devos.png"
    install -m 644 packaging/arch/devos.desktop "$stage/devos.desktop"
    sed "s/^pkgver=.*/pkgver=$version/" packaging/arch/PKGBUILD > "$stage/PKGBUILD"
    (
      cd "$stage"
      makepkg --geninteg >> "$stage/PKGBUILD.checksums"
      cat "$stage/PKGBUILD.checksums" >> "$stage/PKGBUILD"
      export PKGDEST="$CARGO_TARGET_DIR/release/bundle/arch"
      export PKGEXT=.pkg.tar.zst
      mkdir -p "$PKGDEST"
      makepkg --force
      sha256sum "$PKGDEST/devos-$version-1-x86_64.pkg.tar.zst"
    )
    ;;
  intel-gpu-deb|intel-gpu-rpm|intel-gpu-arch)
    exec bash scripts/package-intel-gpu.sh "${1#intel-gpu-}"
    ;;
  *)
    printf 'Usage: bun run package:linux <deb|rpm|arch|intel-gpu-deb|intel-gpu-rpm|intel-gpu-arch>\n' >&2
    exit 2
    ;;
esac
