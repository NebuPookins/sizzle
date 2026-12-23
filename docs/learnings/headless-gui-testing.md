# Testing the GUI headlessly

- **Start:** `WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman cage -- ./session.sh`. The script should write `$DISPLAY` to a file, then run `sizzle-gtk` with `GDK_BACKEND=x11 GSK_RENDERER=cairo` and scratch `HOME` and `XDG_CONFIG_HOME` directories. Unset `XDG_DATA_HOME` and `XDG_STATE_HOME`.
- **Main window:** click with `xdotool` and take screenshots with `import -window <id> png:out.png`.
- **Settings and other secondary windows:** these can come up 1x1 under `cage`, so clicks and screenshots don't work. Drive them through AT-SPI (Python `gi`, `Atspi` 2.0). Select a notebook tab before looking for the widgets inside it.
- **AT-SPI sees the whole desktop,** including the user's own Sizzle. Always filter by the test process's PID.
- **"Running" status:** each agent tab also opens a shell, which keeps the project marked as running. To test an agent exiting, set `SHELL=/bin/true`.
- **Stop:** `setsid` can fork, so `$!` may not be `cage`'s PID. Find it with `pgrep -f` on the session script's path.
