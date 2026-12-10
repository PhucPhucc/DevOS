#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

if [[ "$EUID" == 0 ]]; then
  printf 'Build DevOS as a regular user.\n' >&2
  exit 1
fi

if [[ "$(uname -m)" != x86_64 ]]; then
  printf 'DevOS release packaging requires an x86_64 build environment.\n' >&2
  exit 1
fi

export CARGO_TARGET_DIR="$PWD/src-tauri/target"

STAGE_DIR=""
cleanup_stage() {
  if [[ -n "${STAGE_DIR:-}" && -d "$STAGE_DIR" ]]; then
    rm -rf -- "$STAGE_DIR"
  fi
}
trap cleanup_stage EXIT

read_version() {
  local ver
  ver=$(bun -e 'console.log((await Bun.file("package.json").json()).version)')
  if [[ ! "$ver" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    printf 'Invalid package.json version: %s\n' "$ver" >&2
    exit 1
  fi
  printf '%s' "$ver"
}

verify_release_binary() {
  local bin="$CARGO_TARGET_DIR/release/devos"
  if [[ ! -x "$bin" ]]; then
    printf 'Release binary not found at %s\n' "$bin" >&2
    exit 1
  fi
  if ! grep -aFq 'connect-src ipc:;' "$bin"; then
    printf 'Embedded Linux production CSP was not found in %s\n' "$bin" >&2
    exit 1
  fi
  if grep -aFq '127.0.0.1:1420' "$bin"; then
    printf 'Development devUrl reference leaked into %s\n' "$bin" >&2
    exit 1
  fi
  if grep -aFq 'io.github.phucphucc.devos.dev' "$bin"; then
    printf 'Development app identifier leaked into %s\n' "$bin" >&2
    exit 1
  fi
}

build_arch() {
  local version="$1"
  if [[ "${DEVOS_SKIP_TAURI_BUILD:-0}" != "1" || ! -x "$CARGO_TARGET_DIR/release/devos" ]]; then
    bun run tauri build --no-bundle -- --locked
  fi
  verify_release_binary

  STAGE_DIR=$(mktemp -d)
  local stage="$STAGE_DIR"
  install -m 755 "$CARGO_TARGET_DIR/release/devos" "$stage/devos"
  install -m 644 src-tauri/icons/icon.png "$stage/devos.png"
  install -m 644 packaging/arch/devos.desktop "$stage/devos.desktop"
  sed "s/^pkgver=.*/pkgver=$version/" packaging/arch/PKGBUILD > "$stage/PKGBUILD"

  local devos_sha desktop_sha png_sha
  devos_sha=$(sha256sum "$stage/devos" | cut -d' ' -f1)
  desktop_sha=$(sha256sum "$stage/devos.desktop" | cut -d' ' -f1)
  png_sha=$(sha256sum "$stage/devos.png" | cut -d' ' -f1)
  printf "sha256sums=('%s' '%s' '%s')\n" "$devos_sha" "$desktop_sha" "$png_sha" >> "$stage/PKGBUILD"

  local pkgdest="$CARGO_TARGET_DIR/release/bundle/arch"
  local packager="${PACKAGER:-PhucPhucc}"
  local pkg_name="devos-$version-1-x86_64.pkg.tar.zst"
  mkdir -p "$pkgdest"

  if command -v makepkg >/dev/null 2>&1; then
    (
      cd "$stage"
      PACKAGER="$packager" PKGDEST="$pkgdest" PKGEXT=.pkg.tar.zst makepkg --force --nodeps
    )
  elif command -v podman >/dev/null 2>&1; then
    local arch_image="${DEVOS_ARCH_IMAGE:-}"
    if [[ -z "$arch_image" ]]; then
      for candidate in docker.io/library/archlinux:base-devel archlinux:base-devel docker.io/library/archlinux:latest archlinux:latest; do
        if podman image exists "$candidate" 2>/dev/null; then
          arch_image="$candidate"
          break
        fi
      done
      arch_image="${arch_image:-docker.io/library/archlinux:base-devel}"
    fi

    local has_makepkg=0
    if podman run --rm --network=none "$arch_image" sh -c 'command -v makepkg >/dev/null 2>&1' 2>/dev/null; then
      has_makepkg=1
    fi

    local -a net_args=()
    local install_cmd=""
    if [[ "$has_makepkg" == "1" ]]; then
      net_args+=(--network=none)
    else
      install_cmd="pacman -Sy --noconfirm --needed base-devel && "
    fi

    podman run --rm "${net_args[@]}" \
      -v "$stage:/work:ro,Z" \
      -v "$pkgdest:/out:Z" \
      -e "DEVOS_PACKAGER=$packager" \
      -e "PKG_NAME=$pkg_name" \
      "$arch_image" \
      sh -eu -c "${install_cmd}"'
        useradd -m builder
        mkdir -p /home/builder/pkg
        cp -a /work/. /home/builder/pkg/
        printf "PACKAGER=\"%s\"\n" "$DEVOS_PACKAGER" > /home/builder/.makepkg.conf
        chown -R builder:builder /home/builder/pkg /home/builder/.makepkg.conf
        su -s /bin/sh builder -c "cd /home/builder/pkg && PKGEXT=.pkg.tar.zst makepkg --force --nodeps"
        install -m 0644 "/home/builder/pkg/$PKG_NAME" "/out/$PKG_NAME"
      '
  elif command -v docker >/dev/null 2>&1; then
    local arch_image="${DEVOS_ARCH_IMAGE:-}"
    if [[ -z "$arch_image" ]]; then
      for candidate in docker.io/library/archlinux:base-devel archlinux:base-devel docker.io/library/archlinux:latest archlinux:latest; do
        if docker image inspect "$candidate" >/dev/null 2>&1; then
          arch_image="$candidate"
          break
        fi
      done
      arch_image="${arch_image:-docker.io/library/archlinux:base-devel}"
    fi

    if ! docker image inspect "$arch_image" >/dev/null 2>&1; then
      docker pull "$arch_image"
    fi

    local has_makepkg=0
    if docker run --rm --network=none "$arch_image" sh -c 'command -v makepkg >/dev/null 2>&1' 2>/dev/null; then
      has_makepkg=1
    fi

    local -a net_args=()
    local install_cmd=""
    if [[ "$has_makepkg" == "1" ]]; then
      net_args+=(--network=none)
    else
      install_cmd="pacman -Sy --noconfirm --needed base-devel && "
    fi

    docker run --rm "${net_args[@]}" \
      -v "$stage:/work:ro" \
      -v "$pkgdest:/out" \
      -e "DEVOS_PACKAGER=$packager" \
      -e "PKG_NAME=$pkg_name" \
      -e "HOST_UID=$(id -u)" \
      -e "HOST_GID=$(id -g)" \
      "$arch_image" \
      sh -eu -c "${install_cmd}"'
        useradd -m builder
        mkdir -p /home/builder/pkg
        cp -a /work/. /home/builder/pkg/
        printf "PACKAGER=\"%s\"\n" "$DEVOS_PACKAGER" > /home/builder/.makepkg.conf
        chown -R builder:builder /home/builder/pkg /home/builder/.makepkg.conf
        su -s /bin/sh builder -c "cd /home/builder/pkg && PKGEXT=.pkg.tar.zst makepkg --force --nodeps"
        install -m 0644 "/home/builder/pkg/$PKG_NAME" "/out/$PKG_NAME"
        chown "$HOST_UID:$HOST_GID" "/out/$PKG_NAME"
      '
  else
    printf 'Neither makepkg, podman, nor docker was found to build the Arch package.\n' >&2
    exit 1
  fi

  rm -rf -- "$STAGE_DIR"
  STAGE_DIR=""
  sha256sum "$pkgdest/$pkg_name"
}

stage_release() {
  local version="$1"
  verify_release_binary

  local rpm_name="DevOS-$version-1.x86_64.rpm"
  local deb_name="DevOS_${version}_amd64.deb"
  local arch_name="devos-$version-1-x86_64.pkg.tar.zst"

  local rpm_src="$CARGO_TARGET_DIR/release/bundle/rpm/$rpm_name"
  local deb_src="$CARGO_TARGET_DIR/release/bundle/deb/$deb_name"
  local arch_src="$CARGO_TARGET_DIR/release/bundle/arch/$arch_name"

  for artifact in "$rpm_src" "$deb_src" "$arch_src"; do
    if [[ ! -f "$artifact" ]]; then
      printf 'Expected package artifact not found: %s\n' "$artifact" >&2
      exit 1
    fi
  done

  local release_dir="$CARGO_TARGET_DIR/release/bundle/release-$version"
  mkdir -p "$release_dir"
  install -m 0644 "$rpm_src" "$release_dir/$rpm_name"
  install -m 0644 "$deb_src" "$release_dir/$deb_name"
  install -m 0644 "$arch_src" "$release_dir/$arch_name"

  if [[ -n "${DEVOS_GPG_KEY_ID:-}" ]]; then
    if command -v rpmsign >/dev/null 2>&1; then
      rpmsign --addsign --key-id="$DEVOS_GPG_KEY_ID" "$release_dir/$rpm_name"
    else
      printf 'DEVOS_GPG_KEY_ID is set, but rpmsign was not found.\n' >&2
      exit 1
    fi
  fi

  (
    cd "$release_dir"
    sha256sum "$rpm_name" "$deb_name" "$arch_name" > SHA256SUMS
    sha256sum --check SHA256SUMS
    if [[ -n "${DEVOS_GPG_KEY_ID:-}" ]]; then
      if command -v gpg >/dev/null 2>&1; then
        gpg --batch --yes --local-user "$DEVOS_GPG_KEY_ID" --armor --detach-sign -o SHA256SUMS.asc SHA256SUMS
      else
        printf 'DEVOS_GPG_KEY_ID is set, but gpg was not found.\n' >&2
        exit 1
      fi
    fi
  )

  printf 'Staged Linux release %s in %s\n' "$version" "$release_dir"
}

case "${1:-}" in
  deb|rpm)
    bun run tauri build --config '{"bundle":{"active":true}}' --bundles "$1" -- --locked
    verify_release_binary
    ;;
  arch)
    version=$(read_version)
    build_arch "$version"
    ;;
  release)
    version=$(read_version)
    if [[ "${DEVOS_STAGE_ONLY:-0}" != "1" ]]; then
      "$0" deb
      "$0" rpm
      DEVOS_SKIP_TAURI_BUILD=1 "$0" arch
    fi
    stage_release "$version"
    ;;
  intel-gpu-deb|intel-gpu-rpm|intel-gpu-arch)
    exec bash scripts/package-intel-gpu.sh "${1#intel-gpu-}"
    ;;
  *)
    printf 'Usage: bun run package:linux <deb|rpm|arch|release|intel-gpu-deb|intel-gpu-rpm|intel-gpu-arch>\n' >&2
    exit 2
    ;;
esac
