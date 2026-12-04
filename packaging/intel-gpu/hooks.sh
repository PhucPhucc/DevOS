devos_companion_error() {
    printf 'DevOS Intel GPU companion: %s\n' "$1" >&2
    return 1
}

devos_companion_directory() (
    [ -d "$1" ] && [ ! -L "$1" ] || devos_companion_error "untrusted package directory $1" || exit 1
    uid=$(/usr/bin/stat -c '%u' -- "$1") || exit 1
    mode=$(/usr/bin/stat -c '%a' -- "$1") || exit 1
    [ "$uid" = 0 ] && [ "$((0$mode & 0022))" -eq 0 ] || devos_companion_error "untrusted package directory $1"
)

devos_companion_fresh() (
    for directory in / /usr /usr/lib; do
        devos_companion_directory "$directory" || exit 1
    done
    directory=/usr/lib/devos-intel-gpu
    if [ -e "$directory" ] || [ -L "$directory" ]; then
        devos_companion_error 'the companion payload directory already exists'
    fi
)

devos_companion_action() (
    for directory in / /usr /usr/lib /usr/lib/devos-intel-gpu; do
        devos_companion_directory "$directory" || exit 1
    done
    lifecycle=/usr/lib/devos-intel-gpu/intel-gpu-package
    [ -f "$lifecycle" ] && [ ! -L "$lifecycle" ] || devos_companion_error 'missing or untrusted lifecycle executable' || exit 1
    identity=$(/usr/bin/stat -c '%u:%g:%a:%h' -- "$lifecycle") || exit 1
    [ "$identity" = 0:0:700:1 ] || devos_companion_error 'untrusted lifecycle executable attributes' || exit 1
    exec "$lifecycle" "$1"
)
