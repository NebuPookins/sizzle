//! Tells the user when a Claude session becomes blocked on them: a chime, and a
//! desktop notification if no Sizzle window has focus.

use std::cell::{LazyCell, RefCell};
use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::rc::Rc;

use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::Application;

use sizzle_core::claude_hooks::SessionHandle;
use sizzle_core::claude_status::{AgentStatus, Waiting};

use crate::{open_terminal, project_name, AppState, State};

/// The application action a clicked notification invokes. Its parameter is the
/// project's path and the terminal's id.
const OPEN_ACTION: &str = "open-claude-session";

/// A Claude terminal whose process is still running.
struct LiveSession {
    project_path: String,
    session: SessionHandle,
}

fn live_sessions(st: &AppState) -> Vec<LiveSession> {
    st.project_widgets
        .iter()
        .flat_map(|(path, pw)| {
            pw.borrow()
                .live_claude_sessions()
                .map(|session| LiveSession {
                    project_path: path.clone(),
                    session: session.clone(),
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

fn notification_id(terminal_id: u64) -> String {
    format!("claude-terminal-{terminal_id}")
}

/// The desktop notifications that are out: the reason each shows, by terminal
/// id. Clones share the same record.
#[derive(Clone, Default)]
pub(crate) struct Notifications(Rc<RefCell<HashMap<u64, Waiting>>>);

impl Notifications {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }

    /// Take back every notification, as they would otherwise outlive the app.
    pub(crate) fn withdraw_all(&self, app: &Application) {
        let out = self.0.take();
        log::info!(
            "[alerts] shutting down with {} notification(s) out",
            out.len()
        );
        for terminal_id in out.keys() {
            withdraw(app, *terminal_id);
        }
    }
}

/// What to do about one terminal's notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    /// Leave things as they are, whether or not one is out.
    Keep,
    /// Send one giving this reason, replacing any that is out.
    Send(Waiting),
    /// Take back the one that is out.
    Withdraw,
}

/// `shown` is the reason on the notification that is out, `raised` that of an
/// alert just raised, and `now` what the terminal is waiting for. `has_focus`
/// is only asked when the answer depends on it.
fn action(
    shown: Option<Waiting>,
    raised: Option<Waiting>,
    now: Option<Waiting>,
    has_focus: impl Fn() -> bool,
) -> Action {
    match (raised, shown, now) {
        (Some(raised), _, _) if !has_focus() => Action::Send(raised),
        // The new alert makes the notification that is out out of date.
        (Some(_), Some(_), _) => Action::Withdraw,
        (Some(_), None, _) | (None, None, _) => Action::Keep,
        (None, Some(shown), Some(now)) if shown == now => Action::Keep,
        (None, Some(_), Some(now)) if !has_focus() => Action::Send(now),
        (None, Some(_), _) => Action::Withdraw,
    }
}

/// Act on the alerts raised since the last call, and update or withdraw the
/// notifications that are out of date.
///
/// Must not be called while `State` is mutably borrowed.
pub(crate) fn deliver(app: &Application, state: &State, notifications: &Notifications) {
    let sessions = live_sessions(&state.borrow());
    let alerts: Vec<(&LiveSession, Option<Waiting>)> = sessions
        .iter()
        .map(|live| (live, live.session.take_alert()))
        .collect();
    if let Some(most_urgent) = alerts.iter().filter_map(|(_, raised)| *raised).max() {
        play(most_urgent);
    }

    // Copied, so that no borrow is held while calling into GTK.
    let shown = notifications.0.borrow().clone();
    let focused = LazyCell::new(has_focus);
    let actions: Vec<(&LiveSession, Action)> = alerts
        .iter()
        .map(|(live, raised)| {
            let action = action(
                shown.get(&live.session.terminal_id()).copied(),
                *raised,
                live.session.status().and_then(AgentStatus::waiting),
                || *focused,
            );
            (*live, action)
        })
        .collect();
    // Terminals that have gone are not in `actions`, so drop out here.
    let out: HashMap<u64, Waiting> = actions
        .iter()
        .filter_map(|(live, action)| {
            let terminal_id = live.session.terminal_id();
            let reason = match action {
                Action::Keep => shown.get(&terminal_id).copied(),
                Action::Send(waiting) => Some(*waiting),
                Action::Withdraw => None,
            };
            Some((terminal_id, reason?))
        })
        .collect();

    for (live, action) in &actions {
        if let Action::Send(waiting) = action {
            let name = project_name(&state.borrow(), &live.project_path).to_string();
            notify(app, live, &name, *waiting);
        }
    }
    for terminal_id in shown.keys().filter(|id| !out.contains_key(id)) {
        withdraw(app, *terminal_id);
    }
    notifications.0.replace(out);
}

fn withdraw(app: &Application, terminal_id: u64) {
    log::info!("[alerts] terminal {terminal_id}: withdrawing its notification");
    app.withdraw_notification(&notification_id(terminal_id));
}

fn has_focus() -> bool {
    gtk4::Window::list_toplevels()
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk4::Window>().ok())
        .any(|window| window.is_active())
}

fn sound_id(waiting: Waiting) -> &'static str {
    match waiting {
        Waiting::YourTurn => "complete",
        Waiting::ApiError | Waiting::NeedsAnswer | Waiting::NeedsApproval => "window-attention",
    }
}

/// Play the sound theme's chime without blocking the UI.
fn play(waiting: Waiting) {
    let sound = sound_id(waiting);
    log::debug!("[alerts] playing {sound:?} for {waiting:?}");
    // The thread waits for the player, so that it doesn't linger as a zombie.
    let spawned = std::thread::Builder::new()
        .name("chime".into())
        .spawn(move || {
            let output = Command::new("canberra-gtk-play")
                .args(["-i", sound])
                .stdin(Stdio::null())
                .output();
            match output {
                Ok(output) if output.status.success() => {}
                Ok(output) => log::warn!(
                    "[alerts] canberra-gtk-play -i {sound} failed ({}): {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
                Err(e) => log::warn!(
                    "[alerts] could not run canberra-gtk-play -i {sound} (from libcanberra): \
                     {e} ({e:?})"
                ),
            }
        });
    if let Err(e) = spawned {
        log::error!("[alerts] could not start a thread to play {sound:?}: {e} ({e:?})");
    }
}

/// Never includes anything Claude or the user wrote.
fn notify(app: &Application, live: &LiveSession, project_name: &str, waiting: Waiting) {
    let LiveSession {
        project_path,
        session,
    } = live;
    let terminal_id = session.terminal_id();
    let what = match waiting {
        Waiting::YourTurn => "Claude’s turn is over",
        Waiting::ApiError => "Claude hit an API error",
        Waiting::NeedsAnswer => "Claude needs an answer",
        Waiting::NeedsApproval => "Claude needs approval",
    };
    let notification = gio::Notification::new(&format!("{project_name}: {what}"));
    notification.set_body(Some("Click to open the project."));
    notification.set_default_action_and_target_value(
        &format!("app.{OPEN_ACTION}"),
        Some(&(project_path.as_str(), terminal_id).to_variant()),
    );
    log::info!("[alerts] terminal {terminal_id}: notifying {waiting:?} for {project_path:?}");
    app.send_notification(Some(&notification_id(terminal_id)), &notification);
}

/// Register the action behind notification clicks.
pub(crate) fn register_open_action(app: &Application, state: &State) {
    let parameter_type = <(String, u64)>::static_variant_type();
    let action = gio::SimpleAction::new(OPEN_ACTION, Some(&parameter_type));
    let state = state.clone();
    action.connect_activate(move |_, parameter| {
        match parameter.and_then(glib::Variant::get::<(String, u64)>) {
            Some((project_path, terminal_id)) => open(&state, &project_path, terminal_id),
            None => log::error!("[alerts] {OPEN_ACTION}: unexpected parameter {parameter:?}"),
        }
    });
    app.add_action(&action);
}

/// Bring up the main window on the project, on the terminal's tab if it is
/// still open.
fn open(state: &State, project_path: &str, terminal_id: u64) {
    log::info!("[alerts] opening {project_path:?} for terminal {terminal_id}");
    let (window, known) = {
        let st = state.borrow();
        let known = st.project_list.find(project_path).is_some();
        (st.main_window.clone(), known)
    };
    window.present();
    if !known {
        log::warn!("[alerts] cannot open {project_path:?}: no longer in the project list");
        return;
    }
    let found = open_terminal(state, project_path, |st| {
        let pw = st.project_widgets.get(project_path)?.borrow();
        let terminal = pw.terminals.iter().find(|terminal| {
            terminal
                .claude()
                .is_some_and(|claude| claude.terminal_id() == terminal_id)
        })?;
        let widget = terminal.widget()?;
        let page = (0..pw.notebook.n_pages()).find(|page| {
            pw.notebook
                .nth_page(Some(*page))
                .is_some_and(|child| widget.is_ancestor(&child))
        })?;
        Some((pw.notebook.clone(), page, terminal.clone()))
    });
    if !found {
        log::info!("[alerts] terminal {terminal_id} has no open tab any more");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TURN: Option<Waiting> = Some(Waiting::YourTurn);
    const APPROVAL: Option<Waiting> = Some(Waiting::NeedsApproval);

    #[test]
    fn a_new_alert_notifies_only_without_focus() {
        for shown in [None, TURN] {
            assert_eq!(
                action(shown, APPROVAL, APPROVAL, || false),
                Action::Send(Waiting::NeedsApproval)
            );
        }
        assert_eq!(action(None, APPROVAL, APPROVAL, || true), Action::Keep);
        assert_eq!(action(TURN, APPROVAL, APPROVAL, || true), Action::Withdraw);
    }

    #[test]
    fn a_notification_follows_a_changed_reason() {
        assert_eq!(
            action(APPROVAL, None, TURN, || false),
            Action::Send(Waiting::YourTurn)
        );
        assert_eq!(action(APPROVAL, None, TURN, || true), Action::Withdraw);
        for focused in [false, true] {
            assert_eq!(action(TURN, None, TURN, || focused), Action::Keep);
        }
    }

    #[test]
    fn a_notification_is_withdrawn_once_the_wait_is_over() {
        for focused in [false, true] {
            assert_eq!(action(TURN, None, None, || focused), Action::Withdraw);
            assert_eq!(action(None, None, TURN, || focused), Action::Keep);
        }
    }
}
