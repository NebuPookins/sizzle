# Sizzle — Project Memory

## What it is
GTK4 desktop app for "vibe coding" — manages tens to hundreds of local projects, browses them, reads READMEs, and launches AI coding agents (Claude Code, Codex) in project-rooted split terminals. Rust backend + GTK4 native UI.

## Key paths
- Rust entry: `crates/sizzle-gtk/src/main.rs`
- Core library: `crates/sizzle-core/` (scanner, metadata, files, git)
- Terminal emulation: `crates/sizzle-gtk/src/terminal.rs`
- Markdown rendering: `crates/sizzle-gtk/src/markdown.rs`
- Metadata store: `~/.config/sizzle/db.json` (under `$XDG_CONFIG_HOME` if set)
- Workspace manifest: `Cargo.toml` (members: `sizzle-core`, `sizzle-gtk`, `term-proto`)

## Stack
- **Backend**: Rust + GTK4 0.9, alacritty_terminal 0.26, pulldown-cmark 0.12, portable-pty 0.8, serde/serde_json, chrono
- **UI**: GTK4 native widgets (no WebView/HTML)
- **Terminal**: alacritty_terminal based terminal emulation
- **Markdown**: pulldown-cmark parser + PangoCairo rendering

## Architecture notes
- **Single binary**: `sizzle-gtk` binary built via Cargo workspace. No separate renderer process.
- **IPC**: UI-backend communication is in-process via direct Rust function calls. The one exception is Claude hook events, which arrive over a Unix socket (see "Claude session status").
- **State**: `MetadataStore` (JSON file backed) for project metadata; in-memory state for terminal sessions.
- **Terminal**: Uses alacritty_terminal for terminal emulation with PTY reader thread for I/O.
- **Preset commands**: split into program + args with shell quoting (`AgentCommand` in `sizzle-core`); no shell runs them, so nothing is expanded and paths with spaces need quotes. Launch failures are logged and shown in a dialog.
- **Markdown**: pulldown-cmark for parsing, custom PangoCairo rendering in the UI.

## Tags
Heuristics: `.git` directory, README, manifests (`Cargo.toml`, `package.json`, `go.mod`), source file counts. Tag detection scores languages by extension and frameworks by file patterns (React, Next.js, Vue, Angular, Svelte, Electron, Django, Flask, Rails, Godot, etc.).

## Dev command
```
cargo run -p sizzle-gtk
```
(Runs the GTK4 UI — requires DISPLAY on Linux)

## Build for production
```
cargo build --release -p sizzle-gtk
```
The binary will be at `target/release/sizzle-gtk`.

## Critical notes
- GTK4 development libraries are required on the system (libgtk-4-dev on Debian/Ubuntu, gtk4-devel on Fedora, gtk4 on Arch).
- Rust log level is controlled via the `RUST_LOG` env var. The default shows errors only, so use `RUST_LOG=info` when debugging.
- Plain `cargo build` at the repo root builds `target/debug/sizzle` (the root package), not `sizzle-gtk`. For `target/debug/sizzle-gtk`, use `cargo build -p sizzle-gtk`. Plain `cargo test` also covers only the root package, so use `--workspace`.
- Never run a test copy of the app against the real config: each running Sizzle writes back its own copy of all of `db.json`, so two undo each other's changes. Set `XDG_CONFIG_HOME` to a scratch directory. For testing the GUI headlessly, see `docs/learnings/headless-gui-testing.md`.
- Most source files aren't rustfmt-clean, so never run `cargo fmt`. Running `rustfmt` on `lib.rs` also reformats its modules. Only format files that already pass `rustfmt --check`.
- Side panels (project list, git) use `SidePaned` in `side_paned.rs`, not a bare `GtkPaned`. `GtkPaned` turns a width squeezed by a narrow window into the new normal, and `set_resize_*_child(false)` alone doesn't prevent it. Never save a width that came from layout, only from a user's divider move. The Explorer and agent/shell splits are still bare `GtkPaned`s.

## Claude session status
The project list shows whether a Claude Code session launched from Sizzle is working or waiting for you.

- **Code**: pure event/state logic in `crates/sizzle-core/src/claude_status.rs`; socket listener, settings file and the `hook` subcommand in `claude_hooks.rs`; row labels are `StatusLine` in `sizzle-gtk/src/lib.rs`.
- **How**: commands whose program is named `claude` or `claude-*` are launched with `--settings <generated file>` (before the preset's own arguments) and `SIZZLE_SOCKET`/`SIZZLE_TERMINAL_ID`. Claude Code then runs `<sizzle> hook` on each event. The user's and project's settings files are never modified.
- **Assumptions**: every `claude-*` preset forwards its arguments and so accepts `--settings`; Claude Code supports the hook `args` field (exec form).
- **Hook command**: a symlink to `/proc/<sizzle pid>/exe` in the server's private directory, so hooks keep working after the binary is rebuilt or replaced.
- **Hook contract**: `sizzle hook` must print nothing to stdout and exit 0, and is dispatched before GTK init. Its failures go to `~/.local/state/sizzle/claude-hook.log`. Never log prompt text or tool inputs. Timestamps are `CLOCK_BOOTTIME`, not wall clock.
- **Don't make the hooks `async`** to save the ~10 ms per call: a late `PostToolUse` could clear a newer prompt from the same tool.
- **Alerts**: a terminal going from working to any waiting status (or from "your turn"/API error to a finished turn or a prompt) chimes (`canberra-gtk-play`, optional) and, if no Sizzle window has focus, sends a `gio::Notification`; clicking it opens that terminal. Changes the user made (Esc, `Interrupted`, `SessionStarted`) are silent. The rule is `MonitoredSession`, decided at the moment of transition because the UI only polls every 250 ms; delivery is in `sizzle-gtk/src/alerts.rs`.
- **Notification clicks** rely on GLib's `org.freedesktop.Notifications` backend, which handles actions in-process. GLib prefers `org.gtk.Notifications` where present (GNOME), which activates apps by bus name, and a `NON_UNIQUE` app owns none, so clicks are not expected to work there (untested). With dunst's default config, left-click only dismisses; middle-click runs the action.
- **Debugging**: run with `RUST_LOG=info` to see status transitions.
- **Non-obvious events** (checked against Claude Code 2.1.356):
  - `UserPromptSubmit` also fires when a background subagent reports back or a scheduled task fires, so it keeps subagent prompts; `SubagentStop` drops them.
  - `PostToolBatch` clears prompts that got no other event (e.g. a user's `PermissionRequest` hook auto-denying).
  - A main-agent `PreToolUse` after `Stop`/`StopFailure` means Claude carried on by itself.
- **Esc**: it fires no `Interrupt` on a background subagent's prompt, or while hooks are still checking a submitted prompt. So Esc clears subagent prompts, and returns a submitted-but-not-yet-active turn to "your turn". Main-agent prompts are left to `Interrupt`.
- **Known limitations**:
  - No hook fires when you approve a prompt, so Enter, a digit, y or n in a waiting terminal is taken as the answer. In a multi-question prompt (or while typing a free-text answer) the row can read "working" until the next hook event.
  - The same key press clears every open prompt in that terminal, including queued ones from other subagents.
  - Prompts are matched by agent and tool name, so a parallel call to the same tool can clear one early.
  - Only background `subagent` and `workflow` tasks keep a finished turn "working". The others (shell, monitor, teammate, cloud session, MCP task, unknown) may never exit, so the row reads "your turn" even while, say, a background build runs.
  - A prompt blocked by another `UserPromptSubmit` hook reads "working" until the `idle_prompt` notification (about 60s; not sent if you type in the meantime or a background subagent is running).
  - Claude continuing by itself without using a tool (e.g. a text-only reply to a blocking `Stop` hook) still reads "your turn".
  - Esc that only closes a menu before the turn's first tool use shows "your turn" while Claude is still working.
  - A preset that passes its own `--settings` replaces Sizzle's (Claude uses only the last one), so it reports nothing; a warning is logged.
  - A wait that something else resolves (a `PermissionRequest` hook that approves, a blocking `Stop` hook, `/goal`) still alerts, since nothing distinguishes it when it is raised.
  - Manually started sessions, Codex, and settings with `disableAllHooks` report nothing.
