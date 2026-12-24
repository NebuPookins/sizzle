//! I/O around [`crate::claude_status`].
//!
//! Sizzle side: [`HookServer`] listens on a private per-process Unix socket and
//! hands out a [`HookLaunch`] (arguments, environment and status handle) for
//! each Claude terminal. Claude side: [`run_hook`] is the `sizzle hook`
//! subcommand that Claude Code runs, which forwards one event to that socket.

use std::collections::HashMap;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::agent_command::AgentCommand;
use crate::claude_status::{
    hook_subscriptions, parse_hook_input, AgentStatus, HookEvent, MonitoredSession, Timestamp,
    TypedKey, Waiting,
};

const ENV_SOCKET: &str = "SIZZLE_SOCKET";
const ENV_TERMINAL_ID: &str = "SIZZLE_TERMINAL_ID";
const DIR_PREFIX: &str = "sizzle-hooks-";
const SOCKET_FILE: &str = "hooks.sock";
const SETTINGS_FILE: &str = "claude-settings.json";
/// A link to the running image, which is what Claude runs for each hook.
const EXECUTABLE_LINK: &str = "sizzle";
const IO_TIMEOUT: Duration = Duration::from_millis(500);
/// Upper bound on the whole hook process, so it can never stall Claude.
const HOOK_DEADLINE: Duration = Duration::from_secs(3);
const MAX_MESSAGE_BYTES: u64 = 64 * 1024;
const MAX_LOG_BYTES: u64 = 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Message {
    terminal_id: u64,
    at: Timestamp,
    event: HookEvent,
}

/// Whether `command` runs Claude Code: `claude` itself, or a `claude-*`
/// wrapper, which is assumed to forward its arguments to `claude`.
pub fn is_claude_command(command: &AgentCommand) -> bool {
    Path::new(command.program())
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == "claude" || name.starts_with("claude-"))
}

/// Whether a Claude `command` passes `--settings` itself. Claude only uses the
/// last one given, so that replaces ours and no status is reported.
pub fn has_own_settings(command: &AgentCommand) -> bool {
    command
        .args()
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--settings" || arg.starts_with("--settings="))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned: PoisonError<_>| {
        log::error!("[claude-hooks] recovering from a poisoned lock");
        poisoned.into_inner()
    })
}

struct SessionState {
    terminal_id: u64,
    session: Mutex<MonitoredSession>,
    /// Shared by all of a server's sessions.
    changed: Arc<AtomicBool>,
}

/// The live status of one Claude terminal, shared between the listener thread
/// and the UI.
#[derive(Clone)]
pub struct SessionHandle(Arc<SessionState>);

impl SessionHandle {
    /// Tells apart the terminals of one [`HookServer`].
    pub fn terminal_id(&self) -> u64 {
        self.0.terminal_id
    }

    /// What the session has become blocked on since this was last called, if it
    /// still is. See [`MonitoredSession`].
    pub fn take_alert(&self) -> Option<Waiting> {
        let mut session = lock(&self.0.session);
        let (rest, alert) = std::mem::take(&mut *session).take_alert();
        *session = rest;
        alert
    }

    pub fn status(&self) -> Option<AgentStatus> {
        lock(&self.0.session).status()
    }

    /// The user typed `key`, with Ctrl or Alt held if `modified`. Call this
    /// before sending the key, so that hooks it triggers are stamped later.
    pub fn typed(&self, key: TypedKey, modified: bool) {
        if !modified {
            let at = Timestamp::now();
            self.update("UserTyped", |session| session.typed(at, key));
        }
    }

    fn update(&self, cause: &str, transition: impl FnOnce(MonitoredSession) -> MonitoredSession) {
        let mut session = lock(&self.0.session);
        let before = session.status();
        *session = transition(std::mem::take(&mut *session));
        let after = session.status();
        if before != after {
            log::info!(
                "[claude-hooks] terminal {}: {cause}: {before:?} -> {after:?}",
                self.0.terminal_id
            );
        } else {
            log::debug!(
                "[claude-hooks] terminal {}: {cause}: status stays {after:?}",
                self.0.terminal_id
            );
        }
        // An alert can be raised without the status changing, as when a turn
        // ends that already seemed to be over.
        if before != after || session.has_alert() {
            self.0.changed.store(true, Ordering::Release);
        }
    }
}

/// What a terminal needs in order to launch Claude with status reporting.
pub struct HookLaunch {
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub session: SessionHandle,
}

type Registry = Arc<Mutex<HashMap<u64, Weak<SessionState>>>>;

/// The socket listener. Dropping it stops the thread and removes its files.
pub struct HookServer {
    dir: PathBuf,
    registry: Registry,
    next_id: AtomicU64,
    changed: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
}

impl HookServer {
    /// Listen in a new private directory under `$XDG_RUNTIME_DIR`, or the temp
    /// directory. `changed` is set whenever any session's status changes or an
    /// alert is waiting to be taken.
    pub fn start(changed: Arc<AtomicBool>) -> io::Result<Self> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        Self::start_in(&base, changed)
    }

    fn start_in(base: &Path, changed: Arc<AtomicBool>) -> io::Result<Self> {
        let uid = fs::metadata("/proc/self")?.uid();
        remove_stale_dirs(base, uid);
        // The id keeps servers within one process apart.
        static SERVERS: AtomicU64 = AtomicU64::new(0);
        let dir = base.join(format!(
            "{DIR_PREFIX}{}-{}",
            std::process::id(),
            SERVERS.fetch_add(1, Ordering::Relaxed)
        ));
        create_private_dir(&dir, uid)?;
        let socket = dir.join(SOCKET_FILE);
        remove_if_present(&socket)?;
        link_running_image(&dir.join(EXECUTABLE_LINK))?;
        let listener = UnixListener::bind(&socket)
            .map_err(|e| io::Error::new(e.kind(), format!("binding {}: {e}", socket.display())))?;

        let registry: Registry = Arc::default();
        let stopping = Arc::new(AtomicBool::new(false));
        std::thread::Builder::new()
            .name("claude-hooks".into())
            .spawn({
                let registry = registry.clone();
                let stopping = stopping.clone();
                move || listen(listener, registry, stopping)
            })?;
        log::info!("[claude-hooks] listening on {}", socket.display());
        Ok(Self {
            dir,
            registry,
            next_id: AtomicU64::new(1),
            changed,
            stopping,
        })
    }

    /// Write the hook settings file and register a new terminal.
    pub fn prepare_launch(&self) -> io::Result<HookLaunch> {
        let settings = self.dir.join(SETTINGS_FILE);
        let executable = self.dir.join(EXECUTABLE_LINK);
        let socket = self.dir.join(SOCKET_FILE);
        let (Some(settings_arg), Some(socket), Some(executable)) =
            (settings.to_str(), socket.to_str(), executable.to_str())
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("runtime directory {} is not UTF-8", self.dir.display()),
            ));
        };
        write_settings(&settings, executable)?;

        let terminal_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let session = SessionHandle(Arc::new(SessionState {
            terminal_id,
            session: Mutex::default(),
            changed: self.changed.clone(),
        }));
        {
            let mut registry = lock(&self.registry);
            registry.retain(|_, session| session.strong_count() > 0);
            registry.insert(terminal_id, Arc::downgrade(&session.0));
        }
        Ok(HookLaunch {
            args: vec!["--settings".into(), settings_arg.into()],
            env: HashMap::from([
                (ENV_SOCKET.into(), socket.into()),
                (ENV_TERMINAL_ID.into(), terminal_id.to_string()),
            ]),
            session,
        })
    }
}

impl Drop for HookServer {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        // Wake the blocked `accept`.
        if let Err(e) = UnixStream::connect(self.dir.join(SOCKET_FILE)) {
            log::warn!("[claude-hooks] could not wake the listener to stop it: {e}");
        }
        remove_server_dir(&self.dir);
    }
}

fn listen(listener: UnixListener, registry: Registry, stopping: Arc<AtomicBool>) {
    for connection in listener.incoming() {
        if stopping.load(Ordering::Acquire) {
            break;
        }
        match connection.and_then(read_message) {
            Ok(message) => deliver(&registry, message),
            Err(e) => {
                log::error!("[claude-hooks] failed to receive a hook message: {e}");
                // Don't spin if `accept` itself keeps failing.
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    log::debug!("[claude-hooks] listener stopped");
}

fn read_message(stream: UnixStream) -> io::Result<Message> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    let mut bytes = Vec::new();
    stream.take(MAX_MESSAGE_BYTES).read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "undecodable message of {} bytes: {:?}",
                bytes.len(),
                e.classify()
            ),
        )
    })
}

fn deliver(registry: &Registry, message: Message) {
    let Message {
        terminal_id,
        at,
        event,
    } = message;
    // Bound first so that the registry is unlocked before the update.
    let target = lock(registry).get(&terminal_id).and_then(Weak::upgrade);
    match target {
        Some(state) => SessionHandle(state).update(event.name(), |s| s.apply(at, &event)),
        None => log::debug!(
            "[claude-hooks] {} for closed or unknown terminal {terminal_id}",
            event.name()
        ),
    }
}

fn create_private_dir(dir: &Path, uid: u32) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(dir)?;
            if meta.is_dir() && meta.uid() == uid && meta.permissions().mode() & 0o077 == 0 {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "{} exists and is not a private directory of ours",
                        dir.display()
                    ),
                ))
            }
        }
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!("creating {}: {e}", dir.display()),
        )),
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn remove_server_dir(dir: &Path) {
    if let Err(e) = fs::remove_dir_all(dir) {
        log::warn!("[claude-hooks] could not remove {}: {e}", dir.display());
    }
}

/// Remove directories left behind by Sizzle processes that no longer exist.
fn remove_stale_dirs(base: &Path, uid: u32) {
    let entries = match fs::read_dir(base) {
        Ok(entries) => entries,
        Err(e) => {
            log::warn!("[claude-hooks] cannot list {}: {e}", base.display());
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix(DIR_PREFIX))
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            continue;
        };
        let owned = entry.metadata().is_ok_and(|m| m.is_dir() && m.uid() == uid);
        if owned && !Path::new("/proc").join(pid.to_string()).exists() {
            log::info!("[claude-hooks] removing stale {}", entry.path().display());
            remove_server_dir(&entry.path());
        }
    }
}

/// Link `link` to `/proc/<pid>/exe`, which runs the image this process was
/// started from even after the file on disk is rebuilt or deleted. The link
/// lives in the server's directory so that it can't outlive the process and
/// end up naming whatever reuses the pid.
fn link_running_image(link: &Path) -> io::Result<()> {
    let image = format!("/proc/{}/exe", std::process::id());
    remove_if_present(link)?;
    symlink(&image, link).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("linking {} to {image}: {e}", link.display()),
        )
    })
}

fn settings_json(executable: &str) -> serde_json::Value {
    let command = serde_json::json!({
        "type": "command",
        "command": executable,
        "args": ["hook"],
        "timeout": 5,
    });
    let hooks: serde_json::Map<String, serde_json::Value> = hook_subscriptions()
        .into_iter()
        .map(|(event, matcher)| {
            let group = match matcher {
                Some(matcher) => serde_json::json!({ "matcher": matcher, "hooks": [command] }),
                None => serde_json::json!({ "hooks": [command] }),
            };
            (event.to_string(), serde_json::json!([group]))
        })
        .collect();
    serde_json::json!({ "hooks": hooks })
}

fn write_settings(path: &Path, executable: &str) -> io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let context =
        |e: io::Error| io::Error::new(e.kind(), format!("writing {}: {e}", path.display()));
    fs::write(&tmp, settings_json(executable).to_string()).map_err(context)?;
    fs::rename(&tmp, path).map_err(context)
}

// ── The `hook` subcommand ─────────────────────────────────────────────────

/// Read one hook input from stdin and forward it to Sizzle.
///
/// Prints nothing to stdout and returns normally whatever happens, because a
/// hook's output and exit code can change what Claude does. Failures go to
/// `hook_log_path`.
pub fn run_hook() {
    let at = Timestamp::now();
    let watchdog = std::thread::Builder::new().spawn(|| {
        std::thread::sleep(HOOK_DEADLINE);
        log_hook_failure("hook exceeded its deadline; giving up");
        std::process::exit(0);
    });
    if let Err(e) = watchdog {
        log_hook_failure(&format!("could not start the watchdog thread: {e}"));
    }
    std::panic::set_hook(Box::new(|panic| {
        log_hook_failure(&format!("panic: {panic}"));
    }));
    // The panic hook above has already logged anything caught here.
    let _ = std::panic::catch_unwind(|| {
        let socket = std::env::var_os(ENV_SOCKET);
        let terminal_id = std::env::var(ENV_TERMINAL_ID).ok();
        let result = match (socket, terminal_id) {
            (None, None) => Ok(()),
            (Some(socket), Some(id)) => forward(io::stdin().lock(), Path::new(&socket), &id, at),
            _ => Err(format!(
                "only one of {ENV_SOCKET} and {ENV_TERMINAL_ID} is set"
            )),
        };
        if let Err(e) = result {
            log_hook_failure(&e);
        }
    });
}

fn forward(mut input: impl Read, socket: &Path, id: &str, at: Timestamp) -> Result<(), String> {
    let terminal_id: u64 = id
        .parse()
        .map_err(|e| format!("bad {ENV_TERMINAL_ID} {id:?}: {e}"))?;
    let mut json = Vec::new();
    input
        .read_to_end(&mut json)
        .map_err(|e| format!("terminal {id}: reading stdin: {e}"))?;
    let Some(event) = parse_hook_input(&json).map_err(|e| format!("terminal {id}: {e}"))? else {
        return Ok(());
    };
    let name = event.name();
    let context = |operation: &str, e: io::Error| {
        format!(
            "terminal {id}: {name}: {operation} {}: {e}",
            socket.display()
        )
    };
    let bytes = serde_json::to_vec(&Message {
        terminal_id,
        at,
        event,
    })
    .map_err(|e| format!("terminal {id}: {name}: encoding: {e}"))?;
    let mut stream = UnixStream::connect(socket).map_err(|e| context("connecting to", e))?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| context("configuring", e))?;
    stream
        .write_all(&bytes)
        .map_err(|e| context("writing to", e))
}

/// `$XDG_STATE_HOME/sizzle/claude-hook.log`, or under `~/.local/state`.
fn hook_log_path() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .map(|state| state.join("sizzle/claude-hook.log"))
}

fn log_hook_failure(message: &str) {
    let line = format!(
        "{} pid={} {message}\n",
        chrono::Local::now().to_rfc3339(),
        std::process::id()
    );
    let written = hook_log_path()
        .ok_or_else(|| io::Error::other("neither XDG_STATE_HOME nor HOME is set"))
        .and_then(|path| {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
                fs::rename(&path, path.with_extension("log.old"))?;
            }
            OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&path)?
                .write_all(line.as_bytes())
        });
    if let Err(e) = written {
        // Last resort: stderr of a hook that exits 0 never reaches Claude.
        eprintln!("sizzle hook: {message} (and the log could not be written: {e})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn server() -> (HookServer, Arc<AtomicBool>, PathBuf) {
        let base = std::env::temp_dir().join(format!("szt-{}", uuid::Uuid::new_v4().simple()));
        DirBuilder::new().mode(0o700).create(&base).unwrap();
        let changed = Arc::new(AtomicBool::new(false));
        let server = HookServer::start_in(&base, changed.clone()).unwrap();
        (server, changed, base)
    }

    fn send(launch: &HookLaunch, json: &str) {
        forward(
            json.as_bytes(),
            Path::new(&launch.env[ENV_SOCKET]),
            &launch.env[ENV_TERMINAL_ID],
            Timestamp::now(),
        )
        .unwrap();
    }

    fn wait_for(launch: &HookLaunch, expected: AgentStatus) {
        let start = Instant::now();
        while launch.session.status() != Some(expected) {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "never became {expected:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_hook_event_reaches_only_its_own_terminal() {
        let (server, changed, base) = server();
        let first = server.prepare_launch().unwrap();
        let second = server.prepare_launch().unwrap();
        send(
            &second,
            r#"{"hook_event_name":"UserPromptSubmit","prompt":"hi"}"#,
        );
        wait_for(&second, AgentStatus::Working);
        assert_eq!(first.session.status(), None);
        assert!(changed.load(Ordering::Acquire));
        drop(server);
        fs::remove_dir(base).unwrap();
    }

    #[test]
    fn an_alert_without_a_change_of_status_is_announced() {
        let (server, changed, base) = server();
        let launch = server.prepare_launch().unwrap();
        send(&launch, r#"{"hook_event_name":"UserPromptSubmit"}"#);
        wait_for(&launch, AgentStatus::Working);
        send(&launch, r#"{"hook_event_name":"Stop"}"#);
        wait_for(&launch, AgentStatus::Waiting(Waiting::YourTurn));
        assert_eq!(launch.session.take_alert(), Some(Waiting::YourTurn));
        changed.store(false, Ordering::Release);

        send(&launch, r#"{"hook_event_name":"Stop"}"#);
        let start = Instant::now();
        while !changed.load(Ordering::Acquire) {
            assert!(start.elapsed() < Duration::from_secs(5), "never announced");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(launch.session.take_alert(), Some(Waiting::YourTurn));
        drop(server);
        fs::remove_dir(base).unwrap();
    }

    #[test]
    fn launch_settings_run_the_running_image_as_a_hook() {
        let (server, _, base) = server();
        let launch = server.prepare_launch().unwrap();
        assert_eq!(launch.args[0], "--settings");
        let settings: serde_json::Value =
            serde_json::from_slice(&fs::read(&launch.args[1]).unwrap()).unwrap();
        let hook = &settings["hooks"]["Stop"][0]["hooks"][0];
        assert_eq!(hook["args"], serde_json::json!(["hook"]));
        let command = PathBuf::from(hook["command"].as_str().unwrap());
        assert_eq!(
            fs::canonicalize(&command).unwrap(),
            fs::canonicalize("/proc/self/exe").unwrap()
        );
        drop(server);
        // Gone with the server, without harming what it pointed at.
        assert!(fs::symlink_metadata(&command).is_err());
        assert!(std::env::current_exe().unwrap().exists());
        fs::remove_dir(base).unwrap();
    }

    #[test]
    fn dropping_the_server_removes_its_files() {
        let (server, _, base) = server();
        server.prepare_launch().unwrap();
        drop(server);
        // Fails unless the server's directory is gone.
        fs::remove_dir(base).unwrap();
    }

    #[test]
    fn a_dead_socket_is_an_error() {
        let result = forward(
            &br#"{"hook_event_name":"Stop"}"#[..],
            Path::new("/nonexistent/hooks.sock"),
            "1",
            Timestamp::now(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn a_commands_own_settings_are_recognised() {
        let has_own =
            |command_line: &str| has_own_settings(&AgentCommand::parse(command_line).unwrap());
        assert!(has_own("claude --settings work.json"));
        assert!(has_own("claude --model haiku --settings=work.json"));
        assert!(!has_own("claude"));
        assert!(!has_own("claude --setting-sources user"));
        assert!(!has_own("claude -- --settings"));
    }

    #[test]
    fn claude_commands_are_recognised() {
        let is_claude =
            |command_line: &str| is_claude_command(&AgentCommand::parse(command_line).unwrap());
        for command in [
            "claude",
            "/usr/local/bin/claude",
            "claude-deepseek",
            "'/a b/claude'",
            "claude --resume",
            "claude-x --flag",
        ] {
            assert!(is_claude(command), "{command}");
        }
        for command in [
            "codex",
            "claudette",
            "codex --model claude",
            "env claude",
            "/bin/bash",
        ] {
            assert!(!is_claude(command), "{command}");
        }
    }
}
