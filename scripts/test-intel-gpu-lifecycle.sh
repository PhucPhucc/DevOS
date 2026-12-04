#!/usr/bin/env bash
set -euo pipefail

# Run as container-root in a disposable Arch build image with the two x86_64
# helper binaries mounted read-only. Package-manager transactions are separate.
[[ "$EUID" == 0 && -f /run/.containerenv ]] || {
  printf 'Use a disposable rootless Podman container for this test.\n' >&2
  exit 1
}

bins=${1:?Provide the directory with the compiled helper binaries}
payload=/usr/lib/devos-intel-gpu
active=/usr/lib/devos/intel-gpu-probe
pending=/usr/lib/devos/.intel-gpu-stage/probe
state=/var/lib/devos-intel-gpu/state.json
for path in "$payload" "$(dirname "$active")" "$(dirname "$state")"; do
  [[ ! -e "$path" && ! -L "$path" ]]
done
if getent group devos-gpu >/dev/null; then exit 1; fi

install -d -m 0700 "$payload"
install -m 0600 "$bins/intel-gpu-probe" "$payload/intel-gpu-probe"
install -m 0700 "$bins/intel-gpu-package" "$payload/intel-gpu-package"
lifecycle="$payload/intel-gpu-package"

expect_failure() {
  if "$@"; then
    printf 'Expected failure from %s\n' "$*" >&2
    exit 1
  fi
}

assert_active() {
  [[ "$(stat -c '%U:%G:%a' "$active")" == root:devos-gpu:750 ]]
  [[ "$(getcap "$active")" == "$active cap_perfmon=ep" ]]
  cmp "$active" "$payload/intel-gpu-probe"
}

groupadd --system devos-gpu
expect_failure "$lifecycle" activate
[[ ! -e "$active" ]]
groupdel devos-gpu
ln -s /usr/bin/true "$active"
expect_failure "$lifecycle" activate
[[ "$(readlink "$active")" == /usr/bin/true ]]
unlink "$active"

"$lifecycle" activate
assert_active
useradd -M devos-enrolled
useradd -M devos-outsider
expect_failure runuser -u devos-outsider -- test -x "$active"
gpasswd -a devos-enrolled devos-gpu
runuser -u devos-enrolled -- test -x "$active"

"$lifecycle" prepare
[[ ! -e "$active" ]]
printf 'invalid payload\n' > "$payload/intel-gpu-probe"
expect_failure "$lifecycle" activate
[[ ! -e "$active" ]]
install -m 0600 "$bins/intel-gpu-probe" "$payload/intel-gpu-probe"
"$lifecycle" activate
assert_active
runuser -u devos-enrolled -- test -x "$active"

# Simulate interruptions on either side of the rename, with a durable pending record.
sed -i 's/"active":true/"active":false/' "$state"
mv -T "$active" "$pending"
"$lifecycle" activate
assert_active
sed -i 's/"active":true/"active":false/' "$state"
"$lifecycle" activate
assert_active

# Revocation updates an inode even when another link still references it.
ln "$active" /tmp/devos-test-old-helper
"$lifecycle" remove
[[ ! -e "$active" ]]
[[ "$(stat -c '%a' /tmp/devos-test-old-helper)" == 600 ]]
[[ -z "$(getcap /tmp/devos-test-old-helper)" ]]
expect_failure "$lifecycle" activate
expect_failure runuser -u devos-enrolled -- test -x "$active"
gpasswd -d devos-enrolled devos-gpu
"$lifecycle" activate
assert_active
expect_failure runuser -u devos-enrolled -- test -x "$active"
"$lifecycle" remove
"$lifecycle" remove
[[ ! -e "$active" ]]

printf 'Companion lifecycle passed in a disposable container.\n'
