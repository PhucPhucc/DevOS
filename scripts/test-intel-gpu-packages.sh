#!/usr/bin/env bash
set -euo pipefail
trap 'printf "Package verification failed at line %s\n" "$LINENO" >&2' ERR

# Run inside a fresh rootless Podman container as its root account.
[[ "$EUID" == 0 && -f /run/.containerenv ]] || {
  printf 'Use a disposable rootless Podman container for this test.\n' >&2
  exit 1
}

format=${1:?Provide rpm, deb, or arch}
scenario=${2:?Provide lifecycle, collision, or blocked}
base=${3:?Provide the baseline companion archive}
package=devos-intel-gpu
group=devos-gpu
helper=/usr/lib/devos/intel-gpu-probe
payload=/usr/lib/devos-intel-gpu/intel-gpu-probe
state=/var/lib/devos-intel-gpu/state.json
enrolled=devos-enrolled
outsider=devos-outsider

[[ ! -e "$helper" && ! -L "$helper" && ! -e "$state" && ! -e "$payload" ]]
if getent group "$group" >/dev/null; then exit 1; fi
sysctl_before=$(< /proc/sys/kernel/perf_event_paranoid)

install_package() {
  case "$format" in
    rpm) rpm -U --oldpackage --replacepkgs "$1" ;;
    deb) dpkg -i "$1" ;;
    arch) pacman -U --noconfirm "$1" ;;
    *) return 2 ;;
  esac
}

remove_package() {
  case "$format" in
    rpm) rpm -e "$package" ;;
    deb) dpkg -P "$package" ;;
    arch) pacman -R --noconfirm "$package" ;;
  esac
}

installed_version() {
  case "$format" in
    rpm) rpm -q --qf '%{VERSION}\n' "$package" ;;
    deb) dpkg-query -W -f='${Version}\n' "$package" | cut -d- -f1 ;;
    arch) pacman -Q "$package" | awk '{split($2, version, "-"); print version[1]}' ;;
  esac
}

expect_install_error() {
  local artifact=$1 message=$2
  # Some managers commit archive metadata despite a failed post hook.
  install_package "$artifact" > /tmp/devos-package-error.log 2>&1 || true
  cat /tmp/devos-package-error.log
  grep -Fq "$message" /tmp/devos-package-error.log
  if [[ "$scenario" != collision ]]; then
    [[ ! -e "$helper" && ! -L "$helper" ]]
  fi
}

assert_installed() {
  [[ "$(installed_version)" == "$1" ]]
  [[ "$(stat -c '%U:%G:%a' "$payload")" == root:root:600 ]]
  [[ -z "$(getcap "$payload")" ]]
  [[ "$(stat -c '%U:%G:%a' "$helper")" == root:devos-gpu:750 ]]
  [[ "$(getcap "$helper")" == "$helper cap_perfmon=ep" ]]
  grep -Fq '"active":true' "$state"
  [[ "$(sha256sum "$helper" | cut -d' ' -f1)" == "$(sha256sum "$payload" | cut -d' ' -f1)" ]]
}

can_execute() {
  runuser -u "$1" -- /bin/bash -c '[[ -x "$1" ]]' check-execute "$helper"
}

assert_revoked() {
  if can_execute "$1"; then
    printf '%s can still execute the companion\n' "$1" >&2
    exit 1
  fi
}

assert_enrolled() {
  can_execute "$enrolled" || {
    getent group "$group" >&2
    runuser -u "$enrolled" -- id >&2
    stat -c '%U:%G:%a %n' "$helper" >&2
    stat -c '%a %n' / /usr /usr/lib /usr/lib/devos >&2
    printf 'The enrolled test account cannot execute the helper\n' >&2
    exit 1
  }
}

case "$scenario" in
  lifecycle)
    upgrade=${4:?Provide the upgrade archive}
    broken=${5:?Provide the intentionally broken upgrade archive}
    install_package "$base"
    assert_installed 0.6.0
    [[ -z "$(getent group "$group" | cut -d: -f4)" ]]
    gid=$(getent group "$group" | cut -d: -f3)
    useradd -M "$enrolled"
    useradd -M "$outsider"
    assert_revoked "$outsider"
    gpasswd -a "$enrolled" "$group"
    assert_enrolled
    ln "$helper" /tmp/devos-pre-upgrade-helper

    if [[ "$format" == deb ]]; then
      dpkg --unpack "$upgrade"
      [[ ! -e "$helper" ]]
      dpkg --configure "$package"
    else
      install_package "$upgrade"
    fi
    assert_installed 0.6.1
    [[ "$(getent group "$group" | cut -d: -f3)" == "$gid" ]]
    [[ "$(stat -c '%a' /tmp/devos-pre-upgrade-helper)" == 600 ]]
    [[ -z "$(getcap /tmp/devos-pre-upgrade-helper)" ]]
    assert_enrolled

    expect_install_error "$broken" 'packaged helper is not an x86_64 ELF executable'
    assert_revoked "$enrolled"
    install_package "$upgrade"
    assert_installed 0.6.1
    assert_enrolled
    gpasswd -d "$enrolled" "$group"
    assert_revoked "$enrolled"

    gpasswd -a "$enrolled" "$group"
    remove_package
    [[ ! -e "$helper" && ! -e "$payload" ]]
    grep -Fq '"retired":true' "$state"
    assert_revoked "$enrolled"
    expect_install_error "$base" 'remove old devos-gpu memberships before reinstalling the companion'
    gpasswd -d "$enrolled" "$group"
    if [[ "$format" == deb ]]; then
      dpkg --configure "$package"
    else
      install_package "$base"
    fi
    assert_installed 0.6.0
    [[ "$(getent group "$group" | cut -d: -f3)" == "$gid" ]]
    assert_revoked "$enrolled"
    remove_package
    [[ ! -e "$helper" && ! -e "$payload" ]]
    ;;
  collision)
    groupadd --system "$group"
    unmanaged_group=$(getent group "$group")
    expect_install_error "$base" 'devos-gpu already exists without a companion ownership record'
    [[ ! -e "$helper" && "$(getent group "$group")" == "$unmanaged_group" ]]
    remove_package
    groupdel "$group"

    mkdir -p "$(dirname "$helper")"
    ln -s /usr/bin/true "$helper"
    expect_install_error "$base" 'an unmanaged helper path is occupied'
    [[ "$(readlink "$helper")" == /usr/bin/true ]]
    if getent group "$group" >/dev/null; then exit 1; fi
    unlink "$helper"
    remove_package
    ;;
  blocked)
    install_package "$base"
    assert_installed 0.6.0
    findmnt -no OPTIONS -T "$helper" | tr ',' '\n' | grep -Fxq nosuid
    useradd -M "$enrolled"
    gpasswd -a "$enrolled" "$group"
    assert_enrolled
    if printf '\001' | runuser -u "$enrolled" -- "$helper" > /tmp/devos-probe.stdout 2> /tmp/devos-probe.stderr; then
      printf 'Expected the nosuid mount to block helper capabilities\n' >&2
      exit 1
    fi
    [[ ! -s /tmp/devos-probe.stdout ]]
    cat /tmp/devos-probe.stderr
    remove_package
    [[ ! -e "$helper" && ! -e "$payload" ]]
    ;;
  *) exit 2 ;;
esac

[[ "$(< /proc/sys/kernel/perf_event_paranoid)" == "$sysctl_before" ]]
printf 'PASS %s %s (perf_event_paranoid=%s)\n' "$format" "$scenario" "$sysctl_before"
