#!/bin/sh
# Stage from a trusted, freshly built Cargo bin directory. The prefix/bin
# directory is dedicated to Waing. No shell profile or user state is edited.
set -eu
umask 077
PATH=/usr/bin:/bin
export PATH
fail() { printf '%s\n' "$*" >&2; exit 1; }
[ "$#" = 3 ] || fail "Usage: install-rust.sh stage BUILD STAGE | install STAGE PREFIX | remove PREFIX PREFIX | recover PREFIX PREFIX"
action=$1
source=$2
destination=$3
for path in "$source" "$destination"; do
    case "$path" in /*) ;; *) fail "Use absolute paths" ;; esac
    case "$path" in */../*|*/..|*/./*|*/.|*/|*//*|*'
'*) fail "Use canonical paths" ;; esac
    ancestor=$path
    while [ -n "$ancestor" ]; do
        [ ! -L "$ancestor" ] || fail "Symbolic link in path"
        ancestor=${ancestor%/*}
    done
done
uid=$(id -u)
platform=$(uname -s)
arch=$(uname -m)
case "$platform:$arch" in
    Darwin:arm64|Darwin:x86_64|Linux:x86_64|Linux:aarch64) ;;
    *) fail "Unsupported platform" ;;
esac
metadata() {
    case "$platform" in
        Darwin) stat -f '%u:%l:%Lp' "$1" ;;
        Linux) stat -c '%u:%h:%a' "$1" ;;
    esac
}
owned() {
    [ ! -L "$1" ] || fail "Rejecting a link"
    info=$(metadata "$1")
    case "$info" in "$uid":*) ;; *) fail "Foreign owner" ;; esac
    case "${info##*:}" in *[2367]?|*[2367]) fail "Unsafe permissions" ;; esac
    if [ -f "$1" ]; then
        case "$info" in "$uid":1:*) ;; *) fail "Linked file" ;; esac
    fi
}
digest() {
    case "$platform" in
        Darwin) shasum -a 256 "$1" ;;
        Linux) sha256sum "$1" ;;
    esac
}
manifest() {
    directory=$1
    owned "$directory"
    for name in waing-bots-host waing-runner waing-bots waing; do
        binary="$directory/$name"
        if [ "$name" = waing-bots ] && [ ! -e "$binary" ] && [ ! -L "$binary" ]; then continue; fi
        [ -f "$binary" ] && [ -x "$binary" ] || fail "Missing executable $name"
        owned "$binary"
        case "$platform:$arch:$(file -b "$binary")" in
            Darwin:arm64:Mach-O*arm64*|Darwin:x86_64:Mach-O*x86_64*|Linux:aarch64:ELF*aarch64*|Linux:x86_64:ELF*x86-64*) ;;
            *) fail "Wrong architecture for $name" ;;
        esac
        hash=$(digest "$binary")
        printf '%s %s\n' "$name" "${hash%% *}"
    done
}
verify() {
    [ -d "$1" ] && [ -f "$1/.waing-native" ] || fail "Missing package manifest"
    owned "$1/.waing-native"
    for entry in "$1"/* "$1"/.[!.]* "$1"/..?*; do
        [ -e "$entry" ] || [ -L "$entry" ] || continue
        case "${entry##*/}" in waing|waing-runner|waing-bots-host|waing-bots|.waing-native) ;; *) fail "Foreign package file" ;; esac
    done
    manifest "$1" > "$scratch/check"
    cmp -s "$scratch/check" "$1/.waing-native" || fail "Package mismatch"
}
copy_set() {
    for exe in waing-bots-host waing-runner waing-bots waing; do
        if [ "$exe" = waing-bots ] && [ ! -f "$source/$exe" ]; then continue; fi
        cp "$source/$exe" "$scratch/bin/$exe"
        chmod 700 "$scratch/bin/$exe"
    done
}
case "$action" in
    stage) parent=${destination%/*}; target=$destination ;;
    install|remove|recover) parent=$destination; target=$parent/bin ;;
    *) fail "Unknown action" ;;
esac
if [ "$action" = install ] && [ ! -e "$parent" ]; then mkdir "$parent"; fi
[ -d "$parent" ] || fail "Missing parent"
owned "$parent"
if [ "$action" = install ] && [ -f "$parent/.crates.toml" ]; then
    owned "$parent/.crates.toml"
    if grep -Eq '^"(bots-host|waing-bots-host|waing-cli) ' "$parent/.crates.toml"; then
        fail "Cargo owns this installation (bots-host, waing-bots-host or waing-cli). Choose a dedicated prefix."
    fi
fi
lock=$parent/.waing-install.lock
scratch=$lock
if [ "$action" = recover ]; then
    [ "$source" = "$destination" ] || fail "Expected matching prefixes"
    [ -d "$lock" ] && [ ! -L "$target" ] || fail "No interrupted replacement"
    owned "$lock"
    [ -f "$lock/pid" ] || fail "Missing installer identity"
    owned "$lock/pid"
    pid=$(cat "$lock/pid")
    case "$pid" in ""|0*|*[!0-9]*) fail "Invalid installer identity" ;; esac
    if kill -0 "$pid" 2>/dev/null; then fail "Another installation is active"; fi
    mkdir "$lock/recover" || fail "Another recovery is active"
    trap 'rm -f "$lock/recover/check"; rmdir "$lock/recover"' EXIT
    scratch=$lock/recover
    if [ -d "$target" ]; then
        verify "$target"
        if [ -d "$lock/previous" ] && [ ! -e "$lock/bin" ] && [ ! -L "$lock/bin" ]; then
            obsolete=$lock/previous
        elif [ -d "$lock/bin" ] && [ ! -e "$lock/previous" ] && [ ! -L "$lock/previous" ]; then
            obsolete=$lock/bin
            # A kill during copy can leave only a subset of the staged
            # files. The published target is verified. Do not execute or
            # delete an incomplete set. Retain it outside the active lock.
            if [ ! -e "$obsolete/.waing-native" ] && [ ! -L "$obsolete/.waing-native" ]; then
                owned "$obsolete"
                for entry in "$obsolete"/* "$obsolete"/.[!.]* "$obsolete"/..?*; do
                    [ -e "$entry" ] || [ -L "$entry" ] || continue
                    case "${entry##*/}" in waing|waing-bots|waing-bots-host|waing-runner) ;; *) fail "Foreign package file" ;; esac
                    [ -f "$entry" ] || fail "Invalid partial package"
                    owned "$entry"
                done
                saved=$(mktemp -d "$parent/.waing-interrupted.XXXXXXXX")
                mv "$obsolete" "$saved/bin"
                rm -f "$lock/pid" "$lock/check" "$scratch/check"
                rmdir "$lock/recover" "$lock"
                trap - EXIT
                printf '%s\n' "Retained incomplete package in $saved" >&2
                exit 0
            fi
        else
            fail "Ambiguous replacement"
        fi
        verify "$obsolete"
    else
        verify "$lock/previous"
        verify "$lock/bin"
        mv "$lock/previous" "$target"
        obsolete=$lock/bin
    fi
    rm -f "$obsolete/waing" "$obsolete/waing-bots" "$obsolete/waing-runner" "$obsolete/waing-bots-host" "$obsolete/.waing-native" "$lock/pid" "$lock/check" "$scratch/check"
    rmdir "$obsolete" "$lock/recover" "$lock"
    trap - EXIT
    exit 0
fi
mkdir "$lock" || fail "Another installation is active"
cleanup() {
    # Recovery needs both the previous set and installer identity if
    # interruption occurs immediately after publication.
    if [ -d "$scratch/previous" ] && [ -d "$target" ]; then return 0; fi
    if [ -d "$scratch/previous" ] && [ ! -e "$target" ]; then
        mv "$scratch/previous" "$target" || return 1
    fi
    rm -f "$scratch/pid" "$scratch/check" "$scratch/bin/waing" "$scratch/bin/waing-bots" "$scratch/bin/waing-runner" "$scratch/bin/waing-bots-host" "$scratch/bin/.waing-native"
    if [ -d "$scratch/bin" ]; then rmdir "$scratch/bin"; fi
    rmdir "$lock"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
printf '%s\n' "$$" > "$scratch/pid"
if [ "$action" = remove ]; then
    [ "$source" = "$destination" ] || fail "Expected matching prefixes"
    verify "$target"
    mv "$target" "$scratch/bin"
    exit 0
fi
mkdir "$scratch/bin"
if [ "$action" = stage ]; then
    [ ! -e "$target" ] || fail "Stage already exists"
    manifest "$source" > "$scratch/bin/.waing-native"
    copy_set
    verify "$scratch/bin"
    version=$("$scratch/bin/waing" --version)
    case "$version" in 'waing '*) ;; *) fail "Wrong CLI" ;; esac
    [ "$("$scratch/bin/waing-bots-host" --identity)" = "waing-bots-host ${version#waing }" ] || fail "Host mismatch"
    [ "$("$scratch/bin/waing-runner" --package-identity)" = "waing-runner ${version#waing }" ] || fail "Runner mismatch"
    if [ -f "$scratch/bin/waing-bots" ]; then
        [ "$("$scratch/bin/waing-bots" --version)" = "Waing ${version#waing } (personal Bots)" ] || fail "Personal client mismatch"
    fi
else
    verify "$source"
    copy_set
    cp "$source/.waing-native" "$scratch/bin/.waing-native"
    verify "$scratch/bin"
    if [ -e "$target" ]; then
        verify "$target"
        if [ -f "$target/waing-bots" ] && [ ! -f "$scratch/bin/waing-bots" ]; then fail "Include the installed Personal client"; fi
        mv "$target" "$scratch/previous"
    fi
fi
mv "$scratch/bin" "$target"
if [ -d "$scratch/previous" ]; then mv "$scratch/previous" "$scratch/bin"; fi
