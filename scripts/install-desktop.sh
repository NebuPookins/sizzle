#!/usr/bin/env bash
# Install a .desktop launcher and icon into the current user's XDG
# directories. The launcher runs scripts/launch.sh from this checkout, so it
# always starts the current code; re-run this only if the checkout moves or
# the launcher template changes. Pass --uninstall to remove them.
set -euo pipefail

cd "$(dirname "$0")/.."

app_id=net.nebupookins.sizzle
root="$PWD"
data_home="${XDG_DATA_HOME:-$HOME/.local/share}"
apps_dir="$data_home/applications"
icon_theme_dir="$data_home/icons/hicolor"

desktop_path="$apps_dir/$app_id.desktop"
icon_path="$icon_theme_dir/scalable/apps/$app_id.svg"

# Escape $1 as a desktop entry string value.
string_value() {
    printf '%s' "${1//\\/\\\\}"
}

# Escape $1 as a quoted program name in a desktop entry's Exec key, so that
# checkout paths may contain spaces and other special characters.
exec_value() {
    local quoted
    quoted="$(printf '%s' "$1" | sed -e 's/[\\"`$]/\\&/g' -e 's/%/%%/g')"
    string_value "\"$quoted\""
}

refresh_caches() {
    update-desktop-database "$apps_dir" 2>/dev/null || true
    gtk-update-icon-cache -q -t "$icon_theme_dir" 2>/dev/null || true
}

if [[ "${1:-}" == "--uninstall" ]]; then
    rm -fv "$desktop_path" "$icon_path"
    refresh_caches
    exit 0
fi

if [[ "$root" == *%* ]]; then
    echo "Warning: the checkout path contains '%', which GLib-based desktops" \
        "(e.g. GNOME) can't launch from. Consider moving it: $root" >&2
fi

install -Dm644 assets/icons/app-icon.svg "$icon_path"
mkdir -p "$apps_dir"
template="$(<"packaging/$app_id.desktop.in")"
template="${template//@EXEC@/"$(exec_value "$root/scripts/launch.sh")"}"
template="${template//@PATH@/"$(string_value "$root")"}"
printf '%s\n' "$template" > "$desktop_path"
chmod 644 "$desktop_path"

if command -v desktop-file-validate >/dev/null; then
    desktop-file-validate "$desktop_path"
fi
refresh_caches

echo "Installed:"
echo "  $icon_path"
echo "  $desktop_path -> $root/scripts/launch.sh"
