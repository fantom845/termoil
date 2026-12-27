use serde::{Deserialize, Serialize};
use std::time::Instant;

const DETAIL_MAX: usize = 80;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    Claude,
    Codex,
}

impl Agent {
    pub fn name(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
        }
    }

    pub fn resume_command(self, session: &str) -> String {
        match self {
            Agent::Claude => format!("claude -r {session}"),
            Agent::Codex => format!("codex resume {session}"),
        }
    }

    pub fn reads_prompts_from_screen(self) -> bool {
        match self {
            Agent::Claude => false,
            Agent::Codex => true,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct HookEvent {
    pub pane: u64,
    pub agent: Agent,
    pub event: String,
    pub at_ms: u64,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

pub fn valid_session(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    Permission,
    Question,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Working,
    NeedsYou(Need),
    Done,
    Idle,
    Error(String),
}

impl State {
    pub fn name(&self) -> &'static str {
        match self {
            State::Working => "working",
            State::NeedsYou(_) => "needs_you",
            State::Done => "done",
            State::Idle => "idle",
            State::Error(_) => "error",
        }
    }

    pub fn reason(&self) -> Option<String> {
        match self {
            State::NeedsYou(Need::Permission) => Some("permission".to_string()),
            State::NeedsYou(Need::Question) => Some("question".to_string()),
            State::Error(reason) if !reason.is_empty() => Some(reason.clone()),
            _ => None,
        }
    }
}

pub struct Hooked {
    pub agent: Agent,
    pub session: Option<String>,
    pub state: State,
    pub since: Instant,
    pub seen: bool,
    last_at: u64,
}

impl Hooked {
    fn new(agent: Agent, now: Instant) -> Self {
        Self {
            agent,
            session: None,
            state: State::Idle,
            since: now,
            seen: true,
            last_at: 0,
        }
    }

    pub fn alerting(&self) -> bool {
        !self.seen
            && matches!(
                self.state,
                State::NeedsYou(_) | State::Done | State::Error(_)
            )
    }

    fn set(&mut self, state: State, now: Instant) {
        self.state = state;
        self.since = now;
        self.seen = false;
    }

    pub fn mark_seen(&mut self, now: Instant) {
        match self.state {
            State::Done => {
                self.state = State::Idle;
                self.since = now;
                self.seen = true;
            }
            State::Error(_) => self.seen = true,
            State::NeedsYou(_) | State::Working | State::Idle => {}
        }
    }

    pub fn dismiss(&mut self, now: Instant) {
        self.mark_seen(now);
        self.seen = true;
    }

    pub fn answered(&mut self, now: Instant) {
        if matches!(self.state, State::NeedsYou(_)) {
            self.set(State::Working, now);
        }
    }
}

pub fn apply(hooked: &mut Option<Hooked>, event: &HookEvent, now: Instant) -> bool {
    let current = hooked.get_or_insert_with(|| Hooked::new(event.agent, now));
    if event.at_ms < current.last_at {
        return false;
    }
    let detail: String = event
        .detail
        .as_deref()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(DETAIL_MAX)
        .collect();
    let switch =
        event.event == "SessionStart" && matches!(detail.as_str(), "resume" | "clear" | "compact");
    match (&current.session, &event.session) {
        (Some(bound), Some(session)) if bound != session => {
            if !switch {
                return false;
            }
            current.session = Some(session.clone());
        }
        (None, Some(session)) => current.session = Some(session.clone()),
        _ => {}
    }
    current.last_at = event.at_ms;
    current.agent = event.agent;
    let next = match event.event.as_str() {
        "SessionStart" if detail == "compact" => return true,
        "UserPromptSubmit" => State::Working,
        "PermissionRequest" => State::NeedsYou(Need::Permission),
        "PreToolUse" => State::NeedsYou(Need::Question),
        "Notification" if detail == "elicitation_dialog" => State::NeedsYou(Need::Question),
        "Stop" => State::Done,
        "StopFailure" => State::Error(detail),
        "SessionStart" => State::Idle,
        "SessionEnd" => {
            current.session = None;
            State::Idle
        }
        _ => return false,
    };
    current.set(next, now);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(name: &str, at_ms: u64, session: &str) -> HookEvent {
        HookEvent {
            pane: 1,
            agent: Agent::Claude,
            event: name.to_string(),
            at_ms,
            session: Some(session.to_string()),
            detail: None,
        }
    }

    fn state(hooked: &Option<Hooked>) -> State {
        hooked.as_ref().expect("hooked").state.clone()
    }

    #[test]
    fn a_turn_raises_and_clears_flags() {
        let now = Instant::now();
        let mut hooked = None;
        assert!(apply(&mut hooked, &event("SessionStart", 1, "s1"), now));
        assert!(!hooked.as_ref().unwrap().alerting());
        apply(&mut hooked, &event("UserPromptSubmit", 2, "s1"), now);
        assert_eq!(state(&hooked), State::Working);
        apply(&mut hooked, &event("PermissionRequest", 3, "s1"), now);
        assert_eq!(state(&hooked), State::NeedsYou(Need::Permission));
        assert!(hooked.as_ref().unwrap().alerting());
        hooked.as_mut().unwrap().answered(now);
        assert_eq!(state(&hooked), State::Working);
        assert!(!hooked.as_ref().unwrap().alerting());
        apply(&mut hooked, &event("Stop", 4, "s1"), now);
        assert!(hooked.as_ref().unwrap().alerting());
        hooked.as_mut().unwrap().mark_seen(now);
        assert_eq!(state(&hooked), State::Idle);
        assert!(!hooked.as_ref().unwrap().alerting());
    }

    #[test]
    fn older_events_are_dropped() {
        let now = Instant::now();
        let mut hooked = None;
        apply(&mut hooked, &event("Stop", 10, "s1"), now);
        assert!(!apply(
            &mut hooked,
            &event("UserPromptSubmit", 9, "s1"),
            now
        ));
        assert_eq!(state(&hooked), State::Done);
    }

    #[test]
    fn a_nested_session_is_ignored_while_the_bound_one_works() {
        let now = Instant::now();
        let mut hooked = None;
        apply(&mut hooked, &event("UserPromptSubmit", 1, "outer"), now);
        assert!(!apply(&mut hooked, &event("SessionStart", 2, "inner"), now));
        assert!(!apply(&mut hooked, &event("Stop", 3, "inner"), now));
        assert_eq!(state(&hooked), State::Working);
        assert_eq!(hooked.as_ref().unwrap().session.as_deref(), Some("outer"));
    }

    fn start(at_ms: u64, session: &str, source: &str) -> HookEvent {
        let mut start = event("SessionStart", at_ms, session);
        start.detail = Some(source.to_string());
        start
    }

    #[test]
    fn a_nested_session_cannot_take_a_finished_pane() {
        let now = Instant::now();
        let mut hooked = None;
        apply(&mut hooked, &event("Stop", 1, "outer"), now);
        assert!(!apply(&mut hooked, &start(2, "inner", "startup"), now));
        assert!(!apply(&mut hooked, &event("SessionEnd", 3, "inner"), now));
        assert_eq!(state(&hooked), State::Done);
        assert!(hooked.as_ref().unwrap().alerting());
        assert!(apply(
            &mut hooked,
            &event("PermissionRequest", 4, "outer"),
            now
        ));
        assert_eq!(state(&hooked), State::NeedsYou(Need::Permission));
    }

    #[test]
    fn a_session_switch_or_end_rebinds_the_pane() {
        let now = Instant::now();
        let mut hooked = None;
        apply(&mut hooked, &event("Stop", 1, "old"), now);
        assert!(apply(&mut hooked, &start(2, "cleared", "clear"), now));
        assert_eq!(hooked.as_ref().unwrap().session.as_deref(), Some("cleared"));
        apply(&mut hooked, &event("SessionEnd", 3, "cleared"), now);
        assert_eq!(hooked.as_ref().unwrap().session, None);
        assert!(apply(
            &mut hooked,
            &event("UserPromptSubmit", 4, "next"),
            now
        ));
        assert_eq!(hooked.as_ref().unwrap().session.as_deref(), Some("next"));
    }

    #[test]
    fn compaction_keeps_the_turn_running() {
        let now = Instant::now();
        let mut hooked = None;
        apply(&mut hooked, &event("UserPromptSubmit", 1, "s"), now);
        assert!(apply(&mut hooked, &start(2, "s", "compact"), now));
        assert_eq!(state(&hooked), State::Working);
    }

    #[test]
    fn a_prompt_seen_but_not_answered_still_alerts() {
        let now = Instant::now();
        let mut hooked = None;
        apply(&mut hooked, &event("PermissionRequest", 1, "s"), now);
        hooked.as_mut().unwrap().mark_seen(now);
        assert!(hooked.as_ref().unwrap().alerting());
        hooked.as_mut().unwrap().dismiss(now);
        assert!(!hooked.as_ref().unwrap().alerting());
        apply(&mut hooked, &event("StopFailure", 2, "s"), now);
        hooked.as_mut().unwrap().mark_seen(now);
        assert!(!hooked.as_ref().unwrap().alerting());
    }

    #[test]
    fn questions_and_failures_alert() {
        let now = Instant::now();
        let mut hooked = None;
        apply(&mut hooked, &event("PreToolUse", 1, "s"), now);
        assert_eq!(state(&hooked), State::NeedsYou(Need::Question));
        let mut note = event("Notification", 2, "s");
        note.detail = Some("idle_prompt".to_string());
        assert!(!apply(&mut hooked, &note, now));
        note.detail = Some("elicitation_dialog".to_string());
        note.at_ms = 3;
        assert!(apply(&mut hooked, &note, now));
        let mut failure = event("StopFailure", 4, "s");
        failure.detail = Some("rate_limit\u{1b}]52;c;x\u{7}".to_string());
        apply(&mut hooked, &failure, now);
        assert_eq!(
            state(&hooked).reason().as_deref(),
            Some("rate_limit]52;c;x")
        );
        assert!(hooked.as_ref().unwrap().alerting());
    }

    #[test]
    fn session_ids_are_checked() {
        assert!(valid_session("0b6c3e9a-1f2d-4c5e-9a8b-7c6d5e4f3a2b"));
        assert!(!valid_session(""));
        assert!(!valid_session("a; rm -rf ~"));
        assert!(!valid_session("--dangerously-skip-permissions"));
        assert!(!valid_session(&"a".repeat(129)));
    }
}
