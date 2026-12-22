#!/bin/sh
# Installs Lily for this account, or removes it again:
#
#   ./install-linux.sh              the app, its menu entry and its icon
#   ./install-linux.sh --prefix DIR somewhere other than ~/.local
#   ./install-linux.sh --uninstall  take it all back out
#
# The pieces sit next to this script: `lily` (the binary), `lily.desktop`, and
# the icon (`io.github.ekonop.Lily.svg` or `lily.svg`).
#
# Lily's icon is installed under its own name into the hicolor theme, which is
# what the desktop entry points at: the launcher, the window list, the task
# switcher, the notifications and the tray all find it by that name.
set -eu

prefix="${XDG_DATA_HOME:+$(dirname "$XDG_DATA_HOME")}"
prefix="${prefix:-$HOME/.local}"
uninstall=0

while [ $# -gt 0 ]; do
    case "$1" in
        --prefix)
            [ $# -ge 2 ] || { echo "install-linux.sh: --prefix needs a folder" >&2; exit 2; }
            prefix="$2"
            shift 2
            ;;
        --prefix=*)
            prefix="${1#--prefix=}"
            shift
            ;;
        --uninstall)
            uninstall=1
            shift
            ;;
        -h|--help)
            sed -n '2,9s/^# \{0,1\}//p' "$0"
            exit 0
            ;;
        *)
            echo "install-linux.sh: unknown option $1" >&2
            exit 2
            ;;
    esac
done

here="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
bindir="$prefix/bin"
applications="$prefix/share/applications"
icons="$prefix/share/icons/hicolor/scalable/apps"
desktop="$applications/io.github.ekonop.Lily.desktop"
icon="$icons/io.github.ekonop.Lily.svg"

refresh_caches() {
    command -v update-desktop-database >/dev/null 2>&1 &&
        update-desktop-database "$applications" >/dev/null 2>&1 || true
    command -v gtk-update-icon-cache >/dev/null 2>&1 &&
        gtk-update-icon-cache -q -t "$prefix/share/icons/hicolor" >/dev/null 2>&1 || true
    for kbuild in kbuildsycoca6 kbuildsycoca5; do
        if command -v "$kbuild" >/dev/null 2>&1; then
            "$kbuild" >/dev/null 2>&1 || true
            break
        fi
    done
}

if [ "$uninstall" = 1 ]; then
    rm -f "$bindir/lily" "$desktop" "$icon"
    refresh_caches
    echo "Removed Lily from $prefix"
    exit 0
fi

if [ ! -x "$here/lily" ]; then
    echo "install-linux.sh: no lily binary next to this script ($here)" >&2
    exit 1
fi

source_icon="$here/io.github.ekonop.Lily.svg"
[ -f "$source_icon" ] || source_icon="$here/lily.svg"
if [ ! -f "$source_icon" ]; then
    echo "install-linux.sh: no icon next to this script ($here)" >&2
    exit 1
fi

install -d "$bindir" "$applications" "$icons"
install -m 755 "$here/lily" "$bindir/lily"
install -m 644 "$source_icon" "$icon"

# The entry names the binary by the path it was installed to, so a prefix
# other than ~/.local still starts the installed copy, and keeps Lily's own
# icon name for the desktop to look up in the theme.
escaped="$(printf '%s' "$bindir/lily" | sed 's/[\\&|]/\\&/g')"
sed "s|^Exec=.*|Exec=$escaped %U|" "$here/lily.desktop" > "$desktop.tmp"
chmod 644 "$desktop.tmp"
mv "$desktop.tmp" "$desktop"
refresh_caches

echo "Installed Lily to $bindir/lily"
echo "Menu entry: $desktop"
echo "Icon: $icon"
echo
echo "Start Lily from your app menu so the desktop knows its app id: global"
echo "shortcuts (Settings ▸ Hotkeys) need that, and a terminal launch is refused."
