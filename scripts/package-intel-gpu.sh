#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

if [[ "$EUID" == 0 || "$(uname -m)" != x86_64 ]]; then
  printf 'Build the companion as a regular user on x86_64.\n' >&2
  exit 1
fi

format="${1:-}"
case "$format" in
  deb)
    command -v dpkg-deb >/dev/null
    grep -Eq '^ID="?ubuntu"?$' /etc/os-release && grep -Eq '^VERSION_ID="?24\.04"?$' /etc/os-release || {
      printf 'Build the companion .deb on Ubuntu 24.04.\n' >&2
      exit 1
    }
    ;;
  rpm) command -v rpmbuild >/dev/null ;;
  arch) command -v makepkg >/dev/null ;;
  *) printf 'Usage: package-intel-gpu.sh <deb|rpm|arch>\n' >&2; exit 1 ;;
esac

version=$(sed -nE 's/^[[:space:]]*"version":[[:space:]]*"([0-9]+\.[0-9]+\.[0-9]+)",?[[:space:]]*$/\1/p' package.json)
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
templates="$PWD/packaging/intel-gpu"
out="$PWD/src-tauri/target/release/bundle/intel-gpu/$format"
export CARGO_TARGET_DIR="$PWD/src-tauri/target/intel-gpu-$format"
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
mkdir -p "$out"

cargo build --manifest-path src-tauri/Cargo.toml --locked --release -p intel-gpu-perf --bins
for binary in intel-gpu-probe intel-gpu-package; do
  install -m 0600 "$CARGO_TARGET_DIR/release/$binary" "$stage/$binary"
done

deb_hook() {
  local name="$1"
  {
    printf '#!/bin/sh\nset -eu\n'
    cat "$templates/hooks.sh"
    cat
  } > "$stage/deb/DEBIAN/$name"
  chmod 0755 "$stage/deb/DEBIAN/$name"
}

case "$format" in
  deb)
    payload="$stage/deb/usr/lib/devos-intel-gpu"
    install -d -m 0700 "$payload"
    install -m 0600 "$stage/intel-gpu-probe" "$payload/intel-gpu-probe"
    install -m 0700 "$stage/intel-gpu-package" "$payload/intel-gpu-package"
    mkdir "$stage/deb/DEBIAN"
    cat > "$stage/deb/DEBIAN/control" <<EOF
Package: devos-intel-gpu
Version: $version-1
Architecture: amd64
Maintainer: DevOS contributors
Depends: libc6 (>= 2.39), libgcc-s1, passwd
Description: Optional Intel GPU counter access for DevOS
 Provides an administrator-managed helper for compatible Intel GPU counters.
EOF
    deb_hook preinst <<'EOF'
case "$1" in
    install) devos_companion_fresh ;;
    upgrade) devos_companion_action prepare ;;
esac
EOF
    deb_hook postinst <<'EOF'
case "$1" in
    configure) devos_companion_action activate ;;
esac
EOF
    deb_hook prerm <<'EOF'
case "$1" in
    upgrade|deconfigure) devos_companion_action prepare ;;
    remove) devos_companion_action remove ;;
esac
EOF
    artifact="devos-intel-gpu_${version}-1_amd64.deb"
    dpkg-deb --root-owner-group --build "$stage/deb" "$stage/$artifact"
    ;;
  rpm)
    mkdir -p "$stage/rpm/SOURCES"
    cp "$stage/intel-gpu-probe" "$stage/intel-gpu-package" "$stage/rpm/SOURCES/"
    awk -v file="$templates/hooks.sh" -v version="$version" '
      $0 == "@HOOKS@" {
        while ((getline line < file) > 0) { gsub(/%/, "%%", line); print line }
        close(file); next
      }
      { gsub(/@VERSION@/, version); print }
    ' "$templates/devos-intel-gpu.spec" > "$stage/rpm/devos-intel-gpu.spec"
    rpmbuild -bb --define "_topdir $stage/rpm" --define "_tmppath $stage" \
      --define 'source_date_epoch_from_changelog 0' "$stage/rpm/devos-intel-gpu.spec"
    rpm_files=("$stage"/rpm/RPMS/x86_64/devos-intel-gpu-*.rpm)
    [[ "${#rpm_files[@]}" == 1 && -f "${rpm_files[0]}" ]]
    artifact="${rpm_files[0]##*/}"
    cp "${rpm_files[0]}" "$stage/$artifact"
    ;;
  arch)
    sed "s/@VERSION@/$version/" "$templates/PKGBUILD" > "$stage/PKGBUILD"
    cat "$templates/hooks.sh" > "$stage/devos-intel-gpu.install"
    cat >> "$stage/devos-intel-gpu.install" <<'EOF'
pre_install()  { devos_companion_fresh; }
pre_upgrade()  { devos_companion_action prepare; }
post_install() { devos_companion_action activate; }
post_upgrade() { devos_companion_action activate; }
pre_remove()   { devos_companion_action remove; }
EOF
    (
      cd "$stage"
      makepkg --geninteg > PKGBUILD.checksums
      cat PKGBUILD.checksums >> PKGBUILD
      PKGEXT=.pkg.tar.zst PKGDEST="$stage" makepkg --force --nodeps
    )
    artifact="devos-intel-gpu-$version-1-x86_64.pkg.tar.zst"
    ;;
esac

install -m 0644 "$stage/$artifact" "$out/$artifact"
(cd "$out" && sha256sum "$artifact" | tee "$artifact.sha256")
printf 'Built %s\n' "$out/$artifact"
