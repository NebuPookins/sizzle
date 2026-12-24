# Testing the GUI headlessly

- **Start:** `WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman cage -- ./session.sh`. The script should write `$DISPLAY` to a file, then run `sizzle-gtk` with `GDK_BACKEND=x11 GSK_RENDERER=cairo` and scratch `HOME` and `XDG_CONFIG_HOME` directories. Unset `XDG_DATA_HOME` and `XDG_STATE_HOME`.
- **Main window:** click with `xdotool` and take screenshots with `import -window <id> png:out.png`.
- **Resizing the window:** `cage` forces its client fullscreen, so run a rootful Xwayland inside it (`cage -- Xwayland :77 -geometry 2200x900 -nolisten tcp`) and start Sizzle with `DISPLAY=:77`. Then `xdotool windowsize` works, and so does running a real `xmonad` on that display.
- **Modifier keys don't work:** under `cage`, `xdotool` key presses and clicks reach Sizzle without Shift, Ctrl or Alt (`xdotool key ctrl+a` arrives as a plain `a`). Resetting the keymap with `setxkbmap` doesn't help. Cover modifier handling with unit tests, and say it wasn't tested in the app.
- **Terminal input:** to see exactly what Sizzle sends a program, add an agent preset to the scratch `db.json` that runs a small script. It should put its terminal in raw mode, turn on the modes being tested (e.g. `\x1b[?1000h\x1b[?1006h` for mouse reporting), and log the bytes it reads.
- **Settings and other secondary windows:** these can come up 1x1 under `cage`, so clicks and screenshots don't work. Drive them through AT-SPI (Python `gi`, `Atspi` 2.0). Select a notebook tab before looking for the widgets inside it.
- **AT-SPI sees the whole desktop,** including the user's own Sizzle. Always filter by the test process's PID.
- **"Running" status:** each agent tab also opens a shell, which keeps the project marked as running. To test an agent exiting, set `SHELL=/bin/true`.
- **Stop:** `setsid` can fork, so `$!` may not be `cage`'s PID. Find it with `pgrep -f` on the session script's path.
- **Claude alerts and hooks:** put a fake `claude` first on `PATH`. It should read the `--settings` file and run its `hook` command with event JSON on stdin. Add a stub `canberra-gtk-play` that logs its arguments.
- **Notifications:** run everything under `dbus-run-session`, using a config with no service directories, so the real notification daemon can't be started. Own `org.freedesktop.Notifications` with a small Python `Gio` script that logs `Notify` and `CloseNotification`. It can emit `ActionInvoked` to simulate a click.
- **Focus:** to make Sizzle lose focus, open a second GTK window in the same `cage`, and close it to give focus back.
- **Alert changes need this test, not just unit tests:** the UI only collects alerts when the shared `changed` flag is set, so a correct rule can still make no sound.
- **Panel layout changes need this test, not just unit tests:** those only cover the width calculation, not `GtkPaned`'s behaviour. Run with `RUST_LOG=info,sizzle_gtk::side_paned=debug` to log each panel's width. Check wide → narrow → wide, nudging a divider and putting it back while narrow, F8 then Escape, and switching from a project with many tabs.
