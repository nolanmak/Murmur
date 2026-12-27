#!/bin/sh
# Install or remove the Linux dictation app for one user, or under a prefix.
# Settings and keys are left alone unless --purge is given.
set -eu

usage() {
    cat >&2 <<'USAGE'
Usage: linux-install.sh install [--binary FILE] [--prefix DIR] [--autostart]
       linux-install.sh uninstall [--prefix DIR] [--purge]

  --binary     the built murmur (default: target/release/murmur)
  --prefix     install under DIR instead of ~/.local
  --autostart  open Murmur when you log in
  --purge      also delete Murmur's settings and saved keys file
USAGE
    exit 2
}

fail() {
    echo "error: $1" >&2
    exit 1
}

crate=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
action=${1-}
[ $# -gt 0 ] && shift
binary=$crate/../../target/release/murmur
prefix=
autostart=
purge=
while [ $# -gt 0 ]; do
    case "$action $1" in
        "install --binary") [ $# -gt 1 ] || usage; binary=$2; shift ;;
        "install --prefix" | "uninstall --prefix") [ $# -gt 1 ] || usage; prefix=$2; shift ;;
        "install --autostart") autostart=1 ;;
        "uninstall --purge") purge=1 ;;
        *) usage ;;
    esac
    shift
done

[ -n "${HOME-}" ] || fail "HOME is not set"
# Relative XDG values are ignored, as the specification asks.
case ${XDG_CONFIG_HOME-} in /*) config=$XDG_CONFIG_HOME ;; *) config=$HOME/.config ;; esac
case ${XDG_DATA_HOME-} in /*) data=$XDG_DATA_HOME ;; *) data=$HOME/.local/share ;; esac
if [ -n "$prefix" ]; then
    case $prefix in /*) ;; *) fail "--prefix must be an absolute path" ;; esac
    data=$prefix/share
else
    prefix=$HOME/.local
fi
program=$prefix/bin/murmur
launcher=$data/applications/murmur.desktop
notices=$data/doc/murmur
startup=$config/autostart/murmur.desktop

# Write stdin to $1 with mode $2 by renaming a finished copy into place, so a
# running program keeps its own file and a failure leaves the old one.
place() {
    mkdir -p "$(dirname -- "$1")"
    cat > "$1.new"
    chmod "$2" "$1.new"
    mv -f "$1.new" "$1"
}

# The launcher for this copy. A desktop session's PATH may not include it.
entry() {
    case $program in
        *[\"\`\$\\%]*) fail "the install path has a character a launcher cannot hold" ;;
    esac
    sed "s|^Exec=.*|Exec=\"$(printf %s "$program" | sed 's/[|&]/\\&/g')\" run|" \
        "$crate/packaging/murmur.desktop"
}

case $action in
    install)
        [ -f "$binary" ] && [ -x "$binary" ] ||
            fail "no built murmur at $binary; run cargo build --release --locked -p murmur"
        launch=$(entry)
        place "$program" 755 < "$binary"
        printf '%s\n' "$launch" | place "$launcher" 644
        for notice in LICENSE NOTICE THIRD_PARTY_NOTICES.md; do
            place "$notices/$notice" 644 < "$crate/$notice"
        done
        if [ -n "$autostart" ] || [ -e "$startup" ]; then
            printf '%s\n' "$launch" | place "$startup" 644
        fi
        echo "Installed $program"
        case ":${PATH-}:" in
            *":$prefix/bin:"*) ;;
            *) echo "$prefix/bin is not on your PATH; the application launcher works anyway." ;;
        esac
        ;;
    uninstall)
        rm -f "$program" "$launcher" "$startup" \
            "$notices/LICENSE" "$notices/NOTICE" "$notices/THIRD_PARTY_NOTICES.md"
        [ ! -d "$notices" ] || rmdir "$notices" 2> /dev/null || true
        echo "Removed Murmur"
        if [ -n "$purge" ]; then
            rm -rf "$config/murmur"
            echo "Deleted $config/murmur"
        elif [ -d "$config/murmur" ]; then
            echo "Kept your settings in $config/murmur; --purge deletes them"
        fi
        # Where Linux builds kept settings before they followed XDG.
        earlier="$HOME/Library/Application Support/Murmur"
        [ ! -d "$earlier" ] || echo "Settings from an earlier build are in $earlier"
        ;;
    *) usage ;;
esac
