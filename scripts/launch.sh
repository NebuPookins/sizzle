#!/usr/bin/env bash
# Entry point for the desktop launcher: rebuild the checkout if anything
# changed, then run it. If the build fails, fall back to the last successful
# release binary so the launcher still works mid-refactor.
set -uo pipefail

cd "$(dirname "$0")/.."

bin=target/release/sizzle-gtk
log=target/launch-build.log
mkdir -p target

# Allow one launch at a time, from the build until the app exits. Each running
# Sizzle writes back its own copy of db.json, so two would undo each other's
# changes. The lock is closed (9>&-) for child processes, so that nothing they
# leave behind keeps holding it.
exec 9>target/launch.lock
if ! flock -n 9; then
    notify-send -a Sizzle "Sizzle is already starting or running" \
        "If no window is open yet, it is still building." 2>/dev/null || true
    exit 0
fi

if ! cargo build --release -p sizzle-gtk >"$log" 2>&1 9>&-; then
    if [[ -x "$bin" ]]; then
        notify-send -a Sizzle "Sizzle build failed" \
            "Launching the last successful build. See $PWD/$log" 2>/dev/null || true
    else
        notify-send -a Sizzle -u critical "Sizzle build failed" \
            "No previous build to fall back to. See $PWD/$log" 2>/dev/null || true
        exit 1
    fi
fi

"$bin" "$@" 9>&-
