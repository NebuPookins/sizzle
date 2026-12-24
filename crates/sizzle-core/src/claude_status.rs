//! Pure model of what a Claude Code session is doing, driven by its hook events.
//!
//! No I/O happens here: [`parse_hook_input`] turns hook JSON into a
//! [`HookEvent`], and [`ClaudeSession::apply`] is the state transition.

use std::collections::BTreeMap;

use rustix::time::{clock_gettime, ClockId};
use serde::{Deserialize, Serialize};

/// What to show for a session, ordered from least to most urgent so that
/// `max()` picks the one a user should see.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentStatus {
    Working,
    Waiting(Waiting),
}

/// Why a session is blocked on the user, from least to most urgent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Waiting {
    YourTurn,
    ApiError,
    NeedsAnswer,
    NeedsApproval,
}

impl AgentStatus {
    /// `None` while Claude is working.
    pub fn waiting(self) -> Option<Waiting> {
        match self {
            AgentStatus::Working => None,
            AgentStatus::Waiting(waiting) => Some(waiting),
        }
    }
}

/// Nanoseconds since boot, on a monotonic clock that all processes share
/// (`CLOCK_BOOTTIME`). Captured when a hook process starts, so that events
/// delivered out of order can be recognised; wall-clock steps don't affect it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Timestamp(pub u64);

impl Timestamp {
    pub fn now() -> Self {
        let time = clock_gettime(ClockId::Boottime);
        // Neither field is negative for a time since boot.
        let seconds = u64::try_from(time.tv_sec).unwrap_or_default();
        let nanos = u64::try_from(time.tv_nsec).unwrap_or_default();
        Self(seconds.saturating_mul(1_000_000_000).saturating_add(nanos))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum PromptKind {
    Answer,
    Approval,
}

/// What raised a prompt, used to decide which later event resolves it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum PromptSource {
    Tool(String),
    Elicitation,
    /// The `permission_prompt` notification, which doesn't say what is asking.
    Notification,
}

/// `None` is the main agent; `Some` is a subagent's `agent_id`.
pub(crate) type AgentId = Option<String>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum HookEvent {
    SessionStarted,
    PromptSubmitted,
    Prompted {
        agent: AgentId,
        source: PromptSource,
        kind: PromptKind,
    },
    PermissionNotification {
        agent: AgentId,
    },
    ToolFinished {
        agent: AgentId,
        tool: String,
    },
    ElicitationResolved {
        agent: AgentId,
    },
    /// The main agent is about to run a tool that asks nothing of the user.
    MainToolStarted,
    /// Claude has been sitting at its input prompt for a while.
    IdleNotification,
    /// Every tool call in one of an agent's batches has resolved.
    BatchResolved {
        agent: AgentId,
    },
    /// A subagent finished.
    AgentStopped {
        agent: String,
    },
    Stopped {
        /// Tasks that will bring Claude back to work by themselves.
        has_background_tasks: bool,
    },
    StopFailed,
    Interrupted,
    SessionEnded,
}

impl HookEvent {
    /// A short name for logging, free of any message content.
    pub fn name(&self) -> &'static str {
        match self {
            HookEvent::SessionStarted => "SessionStarted",
            HookEvent::PromptSubmitted => "PromptSubmitted",
            HookEvent::Prompted { .. } => "Prompted",
            HookEvent::PermissionNotification { .. } => "PermissionNotification",
            HookEvent::ToolFinished { .. } => "ToolFinished",
            HookEvent::ElicitationResolved { .. } => "ElicitationResolved",
            HookEvent::MainToolStarted => "MainToolStarted",
            HookEvent::IdleNotification => "IdleNotification",
            HookEvent::BatchResolved { .. } => "BatchResolved",
            HookEvent::AgentStopped { .. } => "AgentStopped",
            HookEvent::Stopped { .. } => "Stopped",
            HookEvent::StopFailed => "StopFailed",
            HookEvent::Interrupted => "Interrupted",
            HookEvent::SessionEnded => "SessionEnded",
        }
    }
}

/// The fields of Claude Code's hook input that Sizzle reads. Prompt text, tool
/// inputs and tool outputs are deliberately not deserialized.
#[derive(Deserialize)]
struct HookInput {
    hook_event_name: String,
    agent_id: Option<String>,
    tool_name: Option<String>,
    source: Option<String>,
    notification_type: Option<String>,
    background_tasks: Option<Vec<BackgroundTask>>,
}

#[derive(Deserialize)]
struct BackgroundTask {
    #[serde(rename = "type")]
    kind: Option<String>,
}

impl BackgroundTask {
    /// Whether Claude will come back to work when this finishes. Anything else
    /// (such as a shell command running a dev server, or a monitor) may run
    /// forever, which would hide that the turn is over.
    fn keeps_claude_working(&self) -> bool {
        matches!(self.kind.as_deref(), Some("subagent" | "workflow"))
    }
}

#[derive(Debug)]
pub(crate) enum HookInputError {
    /// Only the position is kept: serde's message can quote input values.
    Json {
        category: serde_json::error::Category,
        line: usize,
        column: usize,
    },
    MissingToolName {
        event: String,
    },
    MissingAgentId {
        event: String,
    },
}

impl std::fmt::Display for HookInputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HookInputError::Json {
                category,
                line,
                column,
            } => write!(
                f,
                "invalid hook JSON ({category:?} error at line {line} column {column})"
            ),
            HookInputError::MissingToolName { event } => {
                write!(f, "{event} hook input has no tool_name")
            }
            HookInputError::MissingAgentId { event } => {
                write!(f, "{event} hook input has no agent_id")
            }
        }
    }
}

/// Tools whose "permission" prompt is really a question for the user.
const QUESTION_TOOLS: [&str; 2] = ["AskUserQuestion", "ExitPlanMode"];

const PERMISSION_NOTIFICATION: &str = "permission_prompt";
const IDLE_NOTIFICATION: &str = "idle_prompt";
/// Matcher covering both of the above.
const NOTIFICATIONS: &str = "permission_prompt|idle_prompt";

/// The hook events to subscribe to, with their matchers. Keep in step with
/// [`parse_hook_input`], which interprets them.
pub(crate) fn hook_subscriptions() -> [(&'static str, Option<&'static str>); 16] {
    [
        ("SessionStart", None),
        ("UserPromptSubmit", None),
        ("PreToolUse", None),
        ("PermissionRequest", None),
        ("PermissionDenied", None),
        ("PostToolUse", None),
        ("PostToolUseFailure", None),
        ("PostToolBatch", None),
        ("SubagentStop", None),
        ("Elicitation", None),
        ("ElicitationResult", None),
        ("Notification", Some(NOTIFICATIONS)),
        ("Stop", None),
        ("StopFailure", None),
        ("Interrupt", None),
        ("SessionEnd", None),
    ]
}

/// Translate hook input JSON. `Ok(None)` means the event doesn't affect status.
pub(crate) fn parse_hook_input(json: &[u8]) -> Result<Option<HookEvent>, HookInputError> {
    let input: HookInput = serde_json::from_slice(json).map_err(|e| HookInputError::Json {
        category: e.classify(),
        line: e.line(),
        column: e.column(),
    })?;
    let HookInput {
        hook_event_name,
        agent_id: agent,
        tool_name,
        source,
        notification_type,
        background_tasks,
    } = input;
    let tool = || {
        tool_name
            .clone()
            .ok_or_else(|| HookInputError::MissingToolName {
                event: hook_event_name.clone(),
            })
    };
    let prompted = |agent: AgentId, tool: String, otherwise: PromptKind| {
        let kind = if QUESTION_TOOLS.contains(&tool.as_str()) {
            PromptKind::Answer
        } else {
            otherwise
        };
        HookEvent::Prompted {
            agent,
            source: PromptSource::Tool(tool),
            kind,
        }
    };

    Ok(match hook_event_name.as_str() {
        // Compaction restarts the "session" in the middle of a turn.
        "SessionStart" if source.as_deref() == Some("compact") => None,
        "SessionStart" => Some(HookEvent::SessionStarted),
        "UserPromptSubmit" => Some(HookEvent::PromptSubmitted),
        "PermissionRequest" => Some(prompted(agent, tool()?, PromptKind::Approval)),
        "PreToolUse" => {
            let tool = tool()?;
            if QUESTION_TOOLS.contains(&tool.as_str()) {
                Some(prompted(agent, tool, PromptKind::Answer))
            } else {
                agent.is_none().then_some(HookEvent::MainToolStarted)
            }
        }
        "PostToolBatch" => Some(HookEvent::BatchResolved { agent }),
        "SubagentStop" => Some(HookEvent::AgentStopped {
            agent: agent.ok_or_else(|| HookInputError::MissingAgentId {
                event: hook_event_name.clone(),
            })?,
        }),
        "Elicitation" => Some(HookEvent::Prompted {
            agent,
            source: PromptSource::Elicitation,
            kind: PromptKind::Answer,
        }),
        "ElicitationResult" => Some(HookEvent::ElicitationResolved { agent }),
        "PostToolUse" | "PostToolUseFailure" | "PermissionDenied" => {
            Some(HookEvent::ToolFinished {
                agent,
                tool: tool()?,
            })
        }
        "Notification" => match notification_type.as_deref() {
            Some(PERMISSION_NOTIFICATION) => Some(HookEvent::PermissionNotification { agent }),
            Some(IDLE_NOTIFICATION) => Some(HookEvent::IdleNotification),
            _ => None,
        },
        "Stop" => Some(HookEvent::Stopped {
            has_background_tasks: background_tasks
                .is_some_and(|tasks| tasks.iter().any(BackgroundTask::keeps_claude_working)),
        }),
        "StopFailure" => Some(HookEvent::StopFailed),
        "Interrupt" => Some(HookEvent::Interrupted),
        "SessionEnd" => Some(HookEvent::SessionEnded),
        _ => None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    /// A prompt was submitted and the main agent hasn't been heard from since,
    /// so it may still be cancelled without any hook saying so.
    Submitted,
    Working,
    Idle,
    Failed,
}

type Prompts = BTreeMap<(AgentId, PromptSource), PromptKind>;

#[derive(Clone, Debug, Default)]
enum Activity {
    /// No hook has reported yet, or the session ended.
    #[default]
    Unknown,
    Live {
        turn: Turn,
        waiting: Prompts,
    },
}

impl Turn {
    /// The turn after something shows that `agent` is busy. Only the main agent
    /// proves that a submitted prompt got through.
    fn seen(self, agent: &AgentId) -> Self {
        match (self, agent) {
            (Turn::Submitted, None) => Turn::Working,
            (turn, _) => turn,
        }
    }
}

impl Activity {
    /// A prompt can be the first thing heard from a session, which then must
    /// be in the middle of a turn.
    fn into_live(self) -> (Turn, Prompts) {
        match self {
            Activity::Unknown => (Turn::Working, Prompts::new()),
            Activity::Live { turn, waiting } => (turn, waiting),
        }
    }
}

/// The state of one Claude session in one terminal.
#[derive(Clone, Debug, Default)]
pub(crate) struct ClaudeSession {
    /// Events stamped before this belong to a turn that is already over.
    watermark: Timestamp,
    activity: Activity,
}

impl ClaudeSession {
    /// `None` until a hook reports, and again after the session ends.
    pub fn status(&self) -> Option<AgentStatus> {
        match &self.activity {
            Activity::Unknown => None,
            Activity::Live { turn, waiting } => Some(match waiting.values().max() {
                Some(PromptKind::Approval) => AgentStatus::Waiting(Waiting::NeedsApproval),
                Some(PromptKind::Answer) => AgentStatus::Waiting(Waiting::NeedsAnswer),
                None => match turn {
                    Turn::Submitted | Turn::Working => AgentStatus::Working,
                    Turn::Idle => AgentStatus::Waiting(Waiting::YourTurn),
                    Turn::Failed => AgentStatus::Waiting(Waiting::ApiError),
                },
            }),
        }
    }

    /// Whether an event that happened at `at` is too old to matter.
    fn is_stale(&self, at: Timestamp) -> bool {
        at < self.watermark
    }

    /// The session after a hook event that happened at `at`.
    #[must_use]
    pub fn apply(self, at: Timestamp, event: &HookEvent) -> Self {
        if self.is_stale(at) {
            return self;
        }
        let Self {
            watermark,
            activity,
        } = self;
        let boundary = |turn: Turn| Self {
            watermark: at,
            activity: Activity::Live {
                turn,
                waiting: Prompts::new(),
            },
        };
        // A boundary for the main agent only: background subagents may still be
        // waiting on the user.
        let main_boundary = |turn: Turn, activity: Activity| {
            let (_, mut waiting) = activity.into_live();
            waiting.retain(|(agent, _), _| agent.is_some());
            Self {
                watermark: at,
                activity: Activity::Live { turn, waiting },
            }
        };
        match event {
            HookEvent::SessionStarted
            | HookEvent::Interrupted
            | HookEvent::Stopped {
                has_background_tasks: false,
            } => boundary(Turn::Idle),
            // Also fires when a background subagent reports back or a
            // scheduled task fires, while other subagents carry on.
            HookEvent::PromptSubmitted => main_boundary(Turn::Submitted, activity),
            HookEvent::StopFailed => boundary(Turn::Failed),
            HookEvent::Stopped {
                has_background_tasks: true,
            } => main_boundary(Turn::Working, activity),
            HookEvent::SessionEnded => Self {
                watermark: at,
                activity: Activity::Unknown,
            },
            HookEvent::Prompted {
                agent,
                source,
                kind,
            } => {
                let (turn, mut waiting) = activity.into_live();
                waiting.insert((agent.clone(), source.clone()), *kind);
                // The main agent may have carried on by itself after a `Stop`.
                let turn = match agent {
                    None => Turn::Working,
                    Some(_) => turn,
                };
                Self {
                    watermark,
                    activity: Activity::Live { turn, waiting },
                }
            }
            HookEvent::PermissionNotification { agent } => {
                let (turn, mut waiting) = activity.into_live();
                // Only a fallback: a more specific prompt already on record wins.
                if waiting.is_empty() {
                    waiting.insert(
                        (agent.clone(), PromptSource::Notification),
                        PromptKind::Approval,
                    );
                }
                Self {
                    watermark,
                    activity: Activity::Live { turn, waiting },
                }
            }
            // Claude can carry on by itself after a turn ends: another `Stop`
            // hook blocking, `/goal`, or an automatic retry.
            HookEvent::MainToolStarted => {
                let (_, waiting) = activity.into_live();
                Self {
                    watermark,
                    activity: Activity::Live {
                        turn: Turn::Working,
                        waiting,
                    },
                }
            }
            // The only thing heard after another hook blocks a submitted
            // prompt. It says nothing new about a turn Claude got to work on.
            HookEvent::IdleNotification => Self {
                watermark,
                activity: match activity {
                    Activity::Live {
                        turn: Turn::Submitted,
                        waiting,
                    } => Activity::Live {
                        turn: Turn::Idle,
                        waiting,
                    },
                    other => other,
                },
            },
            // Resolving events never revive a finished turn, so a late one is
            // harmless.
            HookEvent::ToolFinished { agent, tool } => Self {
                watermark,
                activity: resolve(activity, agent, |(owner, source)| {
                    owner == agent
                        && match source {
                            PromptSource::Tool(name) => name == tool,
                            PromptSource::Notification => true,
                            PromptSource::Elicitation => false,
                        }
                }),
            },
            HookEvent::ElicitationResolved { agent } => Self {
                watermark,
                activity: resolve(activity, agent, |(owner, source)| {
                    owner == agent && *source == PromptSource::Elicitation
                }),
            },
            // Covers calls that were refused without any per-tool event.
            HookEvent::BatchResolved { agent } => Self {
                watermark,
                activity: resolve(activity, agent, |(owner, source)| {
                    owner == agent && *source != PromptSource::Elicitation
                }),
            },
            HookEvent::AgentStopped { agent } => {
                let stopped = Some(agent.clone());
                Self {
                    watermark,
                    activity: resolve(activity, &stopped, |(owner, _)| *owner == stopped),
                }
            }
        }
    }

    /// The user typed `key` at `at`. No hook fires when a prompt is answered,
    /// nor when a submitted prompt is cancelled, so infer those from the key.
    #[must_use]
    pub fn typed(self, at: Timestamp, key: TypedKey) -> Self {
        let Self {
            watermark,
            activity,
        } = self;
        let Activity::Live { turn, waiting } = activity else {
            return Self {
                watermark,
                activity,
            };
        };
        let after = |turn: Turn, waiting: Prompts| Self {
            watermark: at.max(watermark),
            activity: Activity::Live { turn, waiting },
        };
        let unchanged = |turn: Turn, waiting: Prompts| Self {
            watermark,
            activity: Activity::Live { turn, waiting },
        };
        match key {
            TypedKey::Enter | TypedKey::Choice if !waiting.is_empty() => {
                let turn = match turn {
                    Turn::Submitted => Turn::Submitted,
                    Turn::Working | Turn::Idle | Turn::Failed => Turn::Working,
                };
                after(turn, Prompts::new())
            }
            TypedKey::Enter | TypedKey::Choice => unchanged(turn, waiting),
            // The main agent's prompts are left to the `Interrupt` hook, but a
            // background subagent's may be dismissed without one.
            TypedKey::Escape if waiting.keys().any(|(agent, _)| agent.is_some()) => {
                let mut waiting = waiting;
                waiting.retain(|(agent, _), _| agent.is_none());
                after(turn, waiting)
            }
            // Cancels a prompt that hooks are still checking. If Claude had in
            // fact started, `Interrupt` says the same, or its next tool use
            // shows that it carried on.
            TypedKey::Escape if turn == Turn::Submitted => after(Turn::Idle, waiting),
            TypedKey::Escape => unchanged(turn, waiting),
        }
    }
}

/// What brought about a change of status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cause {
    User,
    /// Claude finished a turn.
    ClaudeEndedTurn,
    /// Anything else Claude did.
    Claude,
}

impl HookEvent {
    fn cause(&self) -> Cause {
        match self {
            HookEvent::Interrupted | HookEvent::SessionStarted => Cause::User,
            HookEvent::Stopped { .. } | HookEvent::StopFailed => Cause::ClaudeEndedTurn,
            HookEvent::PromptSubmitted
            | HookEvent::Prompted { .. }
            | HookEvent::PermissionNotification { .. }
            | HookEvent::ToolFinished { .. }
            | HookEvent::ElicitationResolved { .. }
            | HookEvent::MainToolStarted
            | HookEvent::IdleNotification
            | HookEvent::BatchResolved { .. }
            | HookEvent::AgentStopped { .. }
            | HookEvent::SessionEnded => Cause::Claude,
        }
    }
}

/// Whether the user is still to be told that the session is waiting.
#[derive(Clone, Copy, Debug, Default)]
enum Alert {
    #[default]
    Quiet,
    Pending,
}

/// A [`ClaudeSession`] that remembers whether it has become blocked on the user
/// since they were last told.
///
/// An alert is raised, unless the user brought it about, when the session goes
/// from working to waiting. The model can read "your turn" or "API error" while
/// Claude is in fact carrying on, so it is also raised from those when Claude
/// ends a turn or comes to be waiting on a prompt.
///
/// It lapses if the session stops waiting, or the user changes what it is
/// waiting for, before [`Self::take_alert`] collects it.
#[derive(Clone, Debug, Default)]
pub(crate) struct MonitoredSession {
    session: ClaudeSession,
    alert: Alert,
}

impl MonitoredSession {
    pub fn status(&self) -> Option<AgentStatus> {
        self.session.status()
    }

    /// See [`ClaudeSession::apply`].
    #[must_use]
    pub fn apply(self, at: Timestamp, event: &HookEvent) -> Self {
        // Not just a no-op: a stale end of turn must not raise an alert either.
        if self.session.is_stale(at) {
            return self;
        }
        self.changed_by(event.cause(), |session| session.apply(at, event))
    }

    /// See [`ClaudeSession::typed`].
    #[must_use]
    pub fn typed(self, at: Timestamp, key: TypedKey) -> Self {
        self.changed_by(Cause::User, |session| session.typed(at, key))
    }

    /// Whether [`Self::take_alert`] has something to give.
    pub fn has_alert(&self) -> bool {
        matches!(self.alert, Alert::Pending)
    }

    /// The pending alert, if any, saying what the session is waiting for now.
    #[must_use]
    pub fn take_alert(self) -> (Self, Option<Waiting>) {
        let taken = match self.alert {
            Alert::Quiet => None,
            Alert::Pending => self.status().and_then(AgentStatus::waiting),
        };
        let rest = Self {
            alert: Alert::Quiet,
            ..self
        };
        (rest, taken)
    }

    fn changed_by(
        self,
        cause: Cause,
        transition: impl FnOnce(ClaudeSession) -> ClaudeSession,
    ) -> Self {
        let before = self.status();
        let session = transition(self.session);
        let after = session.status();
        let alert = match (after.and_then(AgentStatus::waiting), cause) {
            (None, _) => Alert::Quiet,
            (Some(_), Cause::User) if before != after => Alert::Quiet,
            (Some(_), Cause::User) => self.alert,
            (Some(now), Cause::Claude | Cause::ClaudeEndedTurn) => match before {
                Some(AgentStatus::Working) => Alert::Pending,
                Some(AgentStatus::Waiting(Waiting::YourTurn | Waiting::ApiError))
                    if cause == Cause::ClaudeEndedTurn
                        || matches!(now, Waiting::NeedsAnswer | Waiting::NeedsApproval) =>
                {
                    Alert::Pending
                }
                None
                | Some(AgentStatus::Waiting(
                    Waiting::YourTurn
                    | Waiting::ApiError
                    | Waiting::NeedsAnswer
                    | Waiting::NeedsApproval,
                )) => self.alert,
            },
        };
        Self { session, alert }
    }
}

/// Drop the prompts that `resolved` matches, because `agent` got past them.
fn resolve(
    activity: Activity,
    agent: &AgentId,
    resolved: impl Fn(&(AgentId, PromptSource)) -> bool,
) -> Activity {
    match activity {
        Activity::Unknown => Activity::Unknown,
        Activity::Live { turn, mut waiting } => {
            waiting.retain(|key, _| !resolved(key));
            Activity::Live {
                turn: turn.seen(agent),
                waiting,
            }
        }
    }
}

/// A key typed (without Ctrl or Alt) that can change what Claude is doing.
/// Arrows and the like only move a selection, so aren't represented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypedKey {
    Enter,
    Escape,
    /// An option number, or y/n.
    Choice,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    /// Feed hook inputs in order, one time unit apart.
    fn run(inputs: &[Value]) -> ClaudeSession {
        inputs
            .iter()
            .zip(1u64..)
            .fold(ClaudeSession::default(), |session, (input, at)| {
                step(session, at, input)
            })
    }

    fn parse(input: &Value) -> Option<HookEvent> {
        parse_hook_input(input.to_string().as_bytes()).expect("valid hook input")
    }

    fn step(session: ClaudeSession, at: u64, input: &Value) -> ClaudeSession {
        match parse(input) {
            Some(event) => session.apply(Timestamp(at), &event),
            None => session,
        }
    }

    fn hook(name: &str) -> Value {
        json!({ "hook_event_name": name })
    }

    fn tool(name: &str, tool: &str) -> Value {
        json!({ "hook_event_name": name, "tool_name": tool })
    }

    fn sub(mut input: Value) -> Value {
        input["agent_id"] = json!("sub-1");
        input
    }

    fn stop_with_background() -> Value {
        stop_with_tasks(&["subagent"])
    }

    fn stop_with_tasks(types: &[&str]) -> Value {
        let tasks: Vec<Value> = types
            .iter()
            .map(|t| json!({ "id": "t", "type": t }))
            .collect();
        json!({ "hook_event_name": "Stop", "background_tasks": tasks })
    }

    fn permission_notification() -> Value {
        json!({ "hook_event_name": "Notification", "notification_type": "permission_prompt" })
    }

    #[test]
    fn events_map_to_statuses() {
        let prompt = hook("UserPromptSubmit");
        let cases = [
            (
                vec![hook("SessionStart")],
                AgentStatus::Waiting(Waiting::YourTurn),
            ),
            (vec![prompt.clone()], AgentStatus::Working),
            (
                vec![prompt.clone(), tool("PermissionRequest", "Bash")],
                AgentStatus::Waiting(Waiting::NeedsApproval),
            ),
            (
                vec![prompt.clone(), tool("PermissionRequest", "AskUserQuestion")],
                AgentStatus::Waiting(Waiting::NeedsAnswer),
            ),
            (
                vec![prompt.clone(), tool("PermissionRequest", "ExitPlanMode")],
                AgentStatus::Waiting(Waiting::NeedsAnswer),
            ),
            (
                vec![prompt.clone(), tool("PreToolUse", "AskUserQuestion")],
                AgentStatus::Waiting(Waiting::NeedsAnswer),
            ),
            (
                vec![prompt.clone(), tool("PreToolUse", "ExitPlanMode")],
                AgentStatus::Waiting(Waiting::NeedsAnswer),
            ),
            (
                vec![prompt.clone(), hook("Elicitation")],
                AgentStatus::Waiting(Waiting::NeedsAnswer),
            ),
            (
                vec![
                    prompt.clone(),
                    hook("Elicitation"),
                    hook("ElicitationResult"),
                ],
                AgentStatus::Working,
            ),
            (
                vec![
                    prompt.clone(),
                    tool("PermissionRequest", "Bash"),
                    tool("PostToolUse", "Bash"),
                ],
                AgentStatus::Working,
            ),
            (
                vec![
                    prompt.clone(),
                    tool("PermissionRequest", "Bash"),
                    tool("PostToolUseFailure", "Bash"),
                ],
                AgentStatus::Working,
            ),
            (
                vec![
                    prompt.clone(),
                    tool("PermissionRequest", "Bash"),
                    tool("PermissionDenied", "Bash"),
                ],
                AgentStatus::Working,
            ),
            (
                vec![prompt.clone(), permission_notification()],
                AgentStatus::Waiting(Waiting::NeedsApproval),
            ),
            (
                vec![prompt.clone(), hook("Stop")],
                AgentStatus::Waiting(Waiting::YourTurn),
            ),
            (
                vec![prompt.clone(), stop_with_background()],
                AgentStatus::Working,
            ),
            (
                vec![prompt.clone(), hook("StopFailure")],
                AgentStatus::Waiting(Waiting::ApiError),
            ),
            (
                vec![
                    prompt.clone(),
                    tool("PermissionRequest", "Bash"),
                    hook("Interrupt"),
                ],
                AgentStatus::Waiting(Waiting::YourTurn),
            ),
        ];
        for (inputs, expected) in cases {
            assert_eq!(run(&inputs).status(), Some(expected), "{inputs:?}");
        }
    }

    #[test]
    fn no_status_before_any_hook_or_after_session_end() {
        assert_eq!(ClaudeSession::default().status(), None);
        let ended = run(&[hook("UserPromptSubmit"), hook("SessionEnd")]);
        assert_eq!(ended.status(), None);
    }

    #[test]
    fn clearing_the_session_ends_idle_in_either_delivery_order() {
        let end = json!({ "hook_event_name": "SessionEnd", "reason": "clear" });
        let start = json!({ "hook_event_name": "SessionStart", "source": "clear" });
        let in_order = step(step(run(&[hook("UserPromptSubmit")]), 10, &end), 11, &start);
        let reversed = step(step(run(&[hook("UserPromptSubmit")]), 11, &start), 10, &end);
        assert_eq!(
            in_order.status(),
            Some(AgentStatus::Waiting(Waiting::YourTurn))
        );
        assert_eq!(
            reversed.status(),
            Some(AgentStatus::Waiting(Waiting::YourTurn))
        );
    }

    #[test]
    fn compaction_does_not_change_status() {
        let compact = json!({ "hook_event_name": "SessionStart", "source": "compact" });
        let session = run(&[hook("UserPromptSubmit"), compact]);
        assert_eq!(session.status(), Some(AgentStatus::Working));
    }

    fn idle_notification() -> Value {
        json!({ "hook_event_name": "Notification", "notification_type": "idle_prompt" })
    }

    #[test]
    fn an_idle_prompt_ends_a_turn_that_never_started() {
        let blocked = run(&[hook("UserPromptSubmit"), idle_notification()]);
        assert_eq!(
            blocked.status(),
            Some(AgentStatus::Waiting(Waiting::YourTurn))
        );

        let started = run(&[
            hook("UserPromptSubmit"),
            tool("PreToolUse", "Bash"),
            idle_notification(),
        ]);
        assert_eq!(started.status(), Some(AgentStatus::Working));
    }

    #[test]
    fn unrelated_notifications_are_ignored() {
        let auth =
            json!({ "hook_event_name": "Notification", "notification_type": "auth_success" });
        let session = run(&[hook("UserPromptSubmit"), auth]);
        assert_eq!(session.status(), Some(AgentStatus::Working));
    }

    #[test]
    fn permission_notification_does_not_downgrade_a_question() {
        let session = run(&[
            hook("UserPromptSubmit"),
            tool("PreToolUse", "AskUserQuestion"),
            permission_notification(),
        ]);
        assert_eq!(
            session.status(),
            Some(AgentStatus::Waiting(Waiting::NeedsAnswer))
        );
    }

    #[test]
    fn another_agents_tool_does_not_clear_a_prompt() {
        let main_waiting = run(&[
            hook("UserPromptSubmit"),
            tool("PermissionRequest", "Bash"),
            sub(tool("PostToolUse", "Bash")),
        ]);
        assert_eq!(
            main_waiting.status(),
            Some(AgentStatus::Waiting(Waiting::NeedsApproval))
        );

        let sub_waiting = run(&[
            hook("UserPromptSubmit"),
            sub(tool("PermissionRequest", "Bash")),
            tool("PostToolUse", "Bash"),
        ]);
        assert_eq!(
            sub_waiting.status(),
            Some(AgentStatus::Waiting(Waiting::NeedsApproval))
        );
    }

    #[test]
    fn a_parallel_tool_of_the_same_agent_does_not_clear_a_prompt() {
        let session = run(&[
            hook("UserPromptSubmit"),
            tool("PermissionRequest", "Bash"),
            tool("PostToolUse", "Read"),
        ]);
        assert_eq!(
            session.status(),
            Some(AgentStatus::Waiting(Waiting::NeedsApproval))
        );
    }

    #[test]
    fn background_subagent_prompt_survives_the_main_agent_stopping() {
        let session = run(&[
            hook("UserPromptSubmit"),
            sub(tool("PermissionRequest", "Bash")),
            stop_with_background(),
        ]);
        assert_eq!(
            session.status(),
            Some(AgentStatus::Waiting(Waiting::NeedsApproval))
        );
    }

    #[test]
    fn only_tasks_that_wake_claude_hide_the_end_of_a_turn() {
        let status =
            |types: &[&str]| run(&[hook("UserPromptSubmit"), stop_with_tasks(types)]).status();
        for kind in [
            "shell",
            "monitor",
            "teammate",
            "cloud session",
            "MCP task",
            "something new",
        ] {
            assert_eq!(
                status(&[kind]),
                Some(AgentStatus::Waiting(Waiting::YourTurn)),
                "{kind}"
            );
        }
        for kind in ["subagent", "workflow"] {
            assert_eq!(
                status(&["shell", kind]),
                Some(AgentStatus::Working),
                "{kind}"
            );
        }
        let untyped = json!({ "hook_event_name": "Stop", "background_tasks": [{ "id": "t" }] });
        let session = run(&[hook("UserPromptSubmit"), untyped]);
        assert_eq!(
            session.status(),
            Some(AgentStatus::Waiting(Waiting::YourTurn))
        );
    }

    #[test]
    fn late_tool_events_do_not_revive_a_finished_turn() {
        for end in [hook("Stop"), hook("StopFailure"), hook("Interrupt")] {
            let finished = run(&[hook("UserPromptSubmit"), end]);
            let before = finished.status();
            let after = step(finished, 100, &tool("PostToolUse", "Bash"));
            assert_eq!(after.status(), before);
        }
    }

    #[test]
    fn events_older_than_the_end_of_the_turn_are_ignored() {
        let stopped = step(run(&[hook("UserPromptSubmit")]), 10, &hook("Stop"));
        let session = step(stopped, 5, &tool("PermissionRequest", "Bash"));
        assert_eq!(
            session.status(),
            Some(AgentStatus::Waiting(Waiting::YourTurn))
        );
    }

    #[test]
    fn answering_a_prompt_means_working() {
        for key in [TypedKey::Enter, TypedKey::Choice] {
            let waiting = run(&[hook("UserPromptSubmit"), tool("PermissionRequest", "Bash")]);
            assert_eq!(
                waiting.typed(Timestamp(50), key).status(),
                Some(AgentStatus::Working)
            );
        }
    }

    #[test]
    fn typing_without_an_open_prompt_changes_nothing() {
        for session in [ClaudeSession::default(), run(&[hook("SessionStart")])] {
            let before = session.status();
            assert_eq!(
                session.typed(Timestamp(50), TypedKey::Enter).status(),
                before
            );
        }
    }

    fn subagent_stop() -> Value {
        sub(hook("SubagentStop"))
    }

    fn escape(session: ClaudeSession) -> ClaudeSession {
        session.typed(Timestamp(50), TypedKey::Escape)
    }

    #[test]
    fn a_submitted_prompt_keeps_subagent_prompts_until_that_subagent_stops() {
        let session = run(&[
            hook("UserPromptSubmit"),
            sub(tool("PermissionRequest", "Bash")),
            hook("UserPromptSubmit"),
        ]);
        assert_eq!(
            session.status(),
            Some(AgentStatus::Waiting(Waiting::NeedsApproval))
        );
        let mut other = subagent_stop();
        other["agent_id"] = json!("sub-2");
        let session = step(session, 10, &other);
        assert_eq!(
            session.status(),
            Some(AgentStatus::Waiting(Waiting::NeedsApproval))
        );
        let session = step(session, 11, &subagent_stop());
        assert_eq!(session.status(), Some(AgentStatus::Working));
    }

    #[test]
    fn a_submitted_prompt_clears_main_agent_prompts() {
        let session = run(&[
            hook("UserPromptSubmit"),
            tool("PermissionRequest", "Bash"),
            hook("UserPromptSubmit"),
        ]);
        assert_eq!(session.status(), Some(AgentStatus::Working));
    }

    #[test]
    fn a_tool_started_after_the_turn_ended_means_working_again() {
        for end in [hook("Stop"), hook("StopFailure")] {
            let finished = step(run(&[hook("UserPromptSubmit")]), 10, &end);
            let before = finished.status();
            let earlier = step(finished.clone(), 9, &tool("PreToolUse", "Bash"));
            assert_eq!(earlier.status(), before);
            let by_subagent = step(finished.clone(), 11, &sub(tool("PreToolUse", "Bash")));
            assert_eq!(by_subagent.status(), before);
            let resumed = step(finished, 11, &tool("PreToolUse", "Bash"));
            assert_eq!(resumed.status(), Some(AgentStatus::Working));
        }
    }

    #[test]
    fn a_question_asked_after_the_turn_ended_leaves_claude_working_once_answered() {
        let session = run(&[
            hook("UserPromptSubmit"),
            hook("Stop"),
            tool("PreToolUse", "AskUserQuestion"),
        ]);
        assert_eq!(
            session.status(),
            Some(AgentStatus::Waiting(Waiting::NeedsAnswer))
        );
        let session = step(session, 10, &tool("PostToolUse", "AskUserQuestion"));
        assert_eq!(session.status(), Some(AgentStatus::Working));
    }

    #[test]
    fn a_resolved_batch_clears_only_that_agents_prompts() {
        let waiting = run(&[
            hook("UserPromptSubmit"),
            tool("PermissionRequest", "Bash"),
            tool("PermissionRequest", "Write"),
        ]);
        let by_subagent = step(waiting.clone(), 10, &sub(hook("PostToolBatch")));
        assert_eq!(
            by_subagent.status(),
            Some(AgentStatus::Waiting(Waiting::NeedsApproval))
        );
        let by_main = step(waiting, 10, &hook("PostToolBatch"));
        assert_eq!(by_main.status(), Some(AgentStatus::Working));

        let notified = run(&[
            hook("UserPromptSubmit"),
            permission_notification(),
            hook("PostToolBatch"),
        ]);
        assert_eq!(notified.status(), Some(AgentStatus::Working));
    }

    #[test]
    fn a_resolved_batch_does_not_revive_a_finished_turn() {
        let session = run(&[
            hook("UserPromptSubmit"),
            hook("Stop"),
            hook("PostToolBatch"),
        ]);
        assert_eq!(
            session.status(),
            Some(AgentStatus::Waiting(Waiting::YourTurn))
        );
    }

    #[test]
    fn escape_dismisses_subagent_prompts_but_not_main_agent_ones() {
        let by_subagent = run(&[
            hook("UserPromptSubmit"),
            sub(tool("PermissionRequest", "Bash")),
            stop_with_background(),
        ]);
        assert_eq!(escape(by_subagent).status(), Some(AgentStatus::Working));

        let by_main = run(&[hook("UserPromptSubmit"), tool("PermissionRequest", "Bash")]);
        assert_eq!(
            escape(by_main).status(),
            Some(AgentStatus::Waiting(Waiting::NeedsApproval))
        );
    }

    #[test]
    fn escape_cancels_a_prompt_claude_has_not_started_on() {
        let submitted = run(&[hook("UserPromptSubmit")]);
        assert_eq!(
            escape(submitted).status(),
            Some(AgentStatus::Waiting(Waiting::YourTurn))
        );

        let started = run(&[hook("UserPromptSubmit"), tool("PreToolUse", "Bash")]);
        assert_eq!(escape(started).status(), Some(AgentStatus::Working));
    }

    #[test]
    fn a_hook_older_than_the_cancelling_escape_is_ignored() {
        let cancelled = escape(run(&[hook("UserPromptSubmit")]));
        let session = step(cancelled, 40, &hook("UserPromptSubmit"));
        assert_eq!(
            session.status(),
            Some(AgentStatus::Waiting(Waiting::YourTurn))
        );
    }

    #[test]
    fn a_later_timestamp_compares_greater() {
        let first = Timestamp::now();
        assert!(Timestamp::now() >= first);
    }

    #[test]
    fn most_urgent_status_is_the_maximum() {
        let all = [
            AgentStatus::Working,
            AgentStatus::Waiting(Waiting::NeedsApproval),
            AgentStatus::Waiting(Waiting::YourTurn),
        ];
        assert_eq!(
            all.into_iter().max(),
            Some(AgentStatus::Waiting(Waiting::NeedsApproval))
        );
        assert!(AgentStatus::Waiting(Waiting::YourTurn) > AgentStatus::Working);
    }

    #[test]
    fn malformed_input_is_an_error_that_does_not_quote_the_input() {
        let error = parse_hook_input(br#"{"hook_event_name": "secret-text"#).unwrap_err();
        assert!(!error.to_string().contains("secret-text"));
        assert!(parse_hook_input(br#"{"hook_event_name":"PostToolUse"}"#).is_err());
    }

    // ── Alerts ────────────────────────────────────────────────────────────

    /// Feed hook inputs to a monitored session, one time unit apart.
    fn monitor(inputs: &[Value]) -> MonitoredSession {
        inputs
            .iter()
            .zip(1u64..)
            .fold(
                MonitoredSession::default(),
                |session, (input, at)| match parse(input) {
                    Some(event) => session.apply(Timestamp(at), &event),
                    None => session,
                },
            )
    }

    fn alert_of(session: MonitoredSession) -> Option<Waiting> {
        session.take_alert().1
    }

    #[test]
    fn going_from_working_to_waiting_alerts() {
        let prompt = hook("UserPromptSubmit");
        let cases = [
            (hook("Stop"), Waiting::YourTurn),
            (hook("StopFailure"), Waiting::ApiError),
            (
                tool("PermissionRequest", "AskUserQuestion"),
                Waiting::NeedsAnswer,
            ),
            (tool("PermissionRequest", "Bash"), Waiting::NeedsApproval),
            (permission_notification(), Waiting::NeedsApproval),
        ];
        for (input, expected) in cases {
            let inputs = [prompt.clone(), input];
            assert_eq!(alert_of(monitor(&inputs)), Some(expected), "{inputs:?}");
        }
    }

    #[test]
    fn other_changes_are_silent() {
        let prompt = hook("UserPromptSubmit");
        let cases = [
            vec![hook("SessionStart")],
            vec![prompt.clone()],
            // Nothing was known to be working.
            vec![hook("Stop")],
            vec![tool("PermissionRequest", "Bash")],
            vec![prompt.clone(), stop_with_background()],
            // The user did it.
            vec![prompt.clone(), hook("Interrupt")],
            vec![prompt.clone(), hook("SessionStart")],
            vec![prompt.clone(), hook("SessionEnd")],
        ];
        for inputs in cases {
            assert_eq!(alert_of(monitor(&inputs)), None, "{inputs:?}");
        }
    }

    #[test]
    fn escaping_a_submitted_prompt_is_silent() {
        let session = monitor(&[hook("UserPromptSubmit")]).typed(Timestamp(5), TypedKey::Escape);
        assert_eq!(
            session.status(),
            Some(AgentStatus::Waiting(Waiting::YourTurn))
        );
        assert_eq!(alert_of(session), None);
    }

    #[test]
    fn an_alert_is_taken_only_once() {
        let (session, first) = monitor(&[hook("UserPromptSubmit"), hook("Stop")]).take_alert();
        assert_eq!(first, Some(Waiting::YourTurn));
        assert_eq!(alert_of(session), None);
    }

    #[test]
    fn moving_between_waiting_states_does_not_alert_again() {
        let (session, _) =
            monitor(&[hook("UserPromptSubmit"), tool("PermissionRequest", "Bash")]).take_alert();
        let session = session.apply(
            Timestamp(5),
            &HookEvent::Prompted {
                agent: None,
                source: PromptSource::Elicitation,
                kind: PromptKind::Answer,
            },
        );
        let session = session.apply(Timestamp(6), &HookEvent::StopFailed);
        assert_eq!(
            session.status(),
            Some(AgentStatus::Waiting(Waiting::ApiError))
        );
        assert_eq!(alert_of(session), None);
    }

    #[test]
    fn an_uncollected_alert_reports_the_current_status() {
        let session = monitor(&[
            hook("UserPromptSubmit"),
            tool("PermissionRequest", "Bash"),
            hook("StopFailure"),
        ]);
        assert_eq!(alert_of(session), Some(Waiting::ApiError));
    }

    #[test]
    fn an_uncollected_alert_lapses_when_the_wait_is_over() {
        // As when a user's `PermissionRequest` hook approves by itself.
        let approved = [
            hook("UserPromptSubmit"),
            tool("PermissionRequest", "Bash"),
            tool("PostToolUse", "Bash"),
        ];
        assert_eq!(alert_of(monitor(&approved)), None);
        let answered = monitor(&approved[..2]).typed(Timestamp(5), TypedKey::Enter);
        assert_eq!(alert_of(answered), None);
    }

    /// A session whose submitted prompt was cancelled or merely seemed to be,
    /// by an Esc stamped `at`.
    fn escaped_at(at: u64) -> MonitoredSession {
        monitor(&[hook("UserPromptSubmit")]).typed(Timestamp(at), TypedKey::Escape)
    }

    fn then(session: MonitoredSession, at: u64, input: &Value) -> MonitoredSession {
        match parse(input) {
            Some(event) => session.apply(Timestamp(at), &event),
            None => session,
        }
    }

    #[test]
    fn a_turn_ending_after_it_seemed_over_alerts() {
        // As when Esc only closed a menu, so Claude had carried on.
        let session = then(escaped_at(5), 6, &hook("Stop"));
        assert_eq!(alert_of(session), Some(Waiting::YourTurn));

        // As when Claude carries on by itself, without using a tool.
        let (session, _) = monitor(&[hook("UserPromptSubmit"), hook("Stop")]).take_alert();
        assert_eq!(
            alert_of(then(session, 5, &hook("Stop"))),
            Some(Waiting::YourTurn)
        );

        // As on an automatic retry that succeeds.
        let (session, _) = monitor(&[hook("UserPromptSubmit"), hook("StopFailure")]).take_alert();
        assert_eq!(
            alert_of(then(session, 5, &hook("Stop"))),
            Some(Waiting::YourTurn)
        );
    }

    #[test]
    fn a_prompt_raised_after_the_turn_seemed_over_alerts() {
        let cases = [
            (hook("Stop"), "AskUserQuestion", Waiting::NeedsAnswer),
            (hook("StopFailure"), "AskUserQuestion", Waiting::NeedsAnswer),
            (hook("Stop"), "ExitPlanMode", Waiting::NeedsAnswer),
        ];
        for (ending, name, expected) in cases {
            let (session, _) = monitor(&[hook("UserPromptSubmit"), ending]).take_alert();
            let session = then(session, 5, &tool("PreToolUse", name));
            assert_eq!(alert_of(session), Some(expected), "{name}");
        }
        let session = then(escaped_at(5), 6, &tool("PermissionRequest", "Bash"));
        assert_eq!(alert_of(session), Some(Waiting::NeedsApproval));
    }

    #[test]
    fn an_end_of_turn_older_than_the_users_change_is_silent() {
        let session = then(escaped_at(5), 4, &hook("Stop"));
        assert_eq!(alert_of(session), None);
        let session = then(escaped_at(5), 4, &hook("StopFailure"));
        assert_eq!(alert_of(session), None);

        let interrupted = then(monitor(&[hook("UserPromptSubmit")]), 5, &hook("Interrupt"));
        assert_eq!(alert_of(then(interrupted, 4, &hook("Stop"))), None);
    }

    #[test]
    fn a_subagent_prompt_resolving_after_the_turn_ended_is_silent() {
        let (session, _) = monitor(&[
            hook("UserPromptSubmit"),
            sub(tool("PermissionRequest", "Bash")),
            hook("Stop"),
        ])
        .take_alert();
        let session = then(session, 5, &sub(tool("PostToolUse", "Bash")));
        assert_eq!(
            session.status(),
            Some(AgentStatus::Waiting(Waiting::YourTurn))
        );
        assert_eq!(alert_of(session), None);
    }

    #[test]
    fn an_idle_notification_on_an_idle_session_is_silent() {
        for ending in [hook("Stop"), hook("StopFailure")] {
            let (session, _) = monitor(&[hook("UserPromptSubmit"), ending]).take_alert();
            assert_eq!(alert_of(then(session, 5, &idle_notification())), None);
        }
    }

    #[test]
    fn a_later_wait_alerts_again() {
        let (session, _) = monitor(&[hook("UserPromptSubmit"), hook("Stop")]).take_alert();
        let session = session
            .apply(Timestamp(5), &HookEvent::PromptSubmitted)
            .apply(Timestamp(6), &HookEvent::StopFailed);
        assert_eq!(alert_of(session), Some(Waiting::ApiError));
    }
}
