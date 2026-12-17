set -eu
umask 077
key=$1
name=$2
cache=${HOME:?}/.vcli-skill-cache-v1
mkdir -m 700 -- "$cache" 2>/dev/null || [ -d "$cache" ]
[ ! -L "$cache" ] && [ "$(stat -c '%u:%a' -- "$cache")" = "$(id -u):700" ] || exit 11
command -v sha256sum >/dev/null || exit 12
blob=$cache/$key
matches() {
    [ -f "$1" ] && [ ! -L "$1" ] || return 1
    actual=$(sha256sum < "$1") || return 1
    [ "${actual%% *}" = "$key" ]
}
if [ "$#" -eq 2 ]; then
    dir=$(mktemp -d "${TMPDIR:-/tmp}/vcli-skill-XXXXXXXXXX")
    file=$dir/$name
    trap 'rm -f -- "$file"; rmdir -- "$dir"' EXIT
    if [ -f "$blob" ] && [ ! -L "$blob" ]; then
        cp -- "$blob" "$file"
        if matches "$file"; then
            printf 'hit %s\n' "$dir"
            trap - EXIT
            exit 0
        fi
        rm -f -- "$file"
    fi
    printf 'miss %s\n' "$dir"
    trap - EXIT
else
    file=$3
    matches "$file" || exit 13
    tmp=$(mktemp "$cache/.upload-XXXXXXXXXX")
    trap 'rm -f -- "$tmp"' EXIT
    cp -- "$file" "$tmp"
    matches "$tmp" || exit 14
    mv -fT -- "$tmp" "$blob"
    printf 'published\n'
fi
