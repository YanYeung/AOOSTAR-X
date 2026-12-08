use crate::hook_contract::{HookSource, NormalizedHookEvent};
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

pub const MAX_SESSIONS_PER_AGENT: usize = 64;
pub const MAX_ACTIVE_TOOLS: usize = 32;
pub const MAX_COMPLETED_TOOL_IDS: usize = 64;
pub const MAX_APPROVAL_NOTICES: usize = 16;
pub const MAX_RETIRED_TURNS: usize = 64;
pub const VISUAL_HOLD_SECS: u64 = 15;
pub const STALE_TTL_SECS: u64 = 180;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentDisplayState {
    Unknown = 0,
    Idle = 1,
    Stale = 2,
    Error = 3,
    Interrupted = 4,
    BackgroundBusy = 5,
    StepDone = 6,
    Thinking = 7,
    RunningTool = 8,
    ApprovalRequested = 9,
    SyncDegraded = 10,
}

impl AgentDisplayState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::Idle => "Idle",
            Self::Stale => "Stale",
            Self::Error => "Error",
            Self::Interrupted => "Interrupted",
            Self::BackgroundBusy => "BackgroundBusy",
            Self::StepDone => "StepDone",
            Self::Thinking => "Thinking",
            Self::RunningTool => "RunningTool",
            Self::ApprovalRequested => "ApprovalRequested",
            Self::SyncDegraded => "SyncDegraded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPhase {
    Unknown,
    Idle,
    Thinking,
    InvocationEnded,
    BackgroundBusy,
    Interrupted(Instant),
    Error(Instant),
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ActiveTool {
    pub call_id: String,
    pub tool_name: String,
    pub started_at: Instant,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ApprovalNotice {
    pub key: String,
    pub call_id: Option<String>,
    pub turn_id: Option<String>,
    pub tool_name: Option<String>,
    pub requested_at: Instant,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SessionState {
    pub session_id: String,
    pub project: Option<String>,
    pub active_tools: HashMap<String, ActiveTool>,
    pub completed_tool_ids: VecDeque<String>,
    pub approval_notices: HashMap<String, ApprovalNotice>,
    /// Codex-only explicit turn identifier. Never populated from Antigravity counters.
    pub current_turn_id: Option<String>,
    pub retired_turns: VecDeque<String>,
    /// Antigravity-only observable counters (for diagnostics; never merged into turn_id).
    pub last_invocation_num: Option<u64>,
    pub last_execution_num: Option<u64>,
    pub last_step_idx: Option<u64>,
    pub phase: SessionPhase,
    pub degraded: bool,
    pub last_event_at: Instant,
}

impl SessionState {
    fn new(session_id: String, now: Instant) -> Self {
        Self {
            session_id,
            project: None,
            active_tools: HashMap::new(),
            completed_tool_ids: VecDeque::new(),
            approval_notices: HashMap::new(),
            current_turn_id: None,
            retired_turns: VecDeque::new(),
            last_invocation_num: None,
            last_execution_num: None,
            last_step_idx: None,
            phase: SessionPhase::Unknown,
            degraded: false,
            last_event_at: now,
        }
    }

    fn retire_current_turn(&mut self) {
        if let Some(prev) = self.current_turn_id.take() {
            if !self.retired_turns.iter().any(|t| t == &prev) {
                if self.retired_turns.len() >= MAX_RETIRED_TURNS {
                    self.retired_turns.pop_front();
                }
                self.retired_turns.push_back(prev);
            }
        }
    }

    fn record_completed_tool(&mut self, call_id: &str) {
        if self.completed_tool_ids.iter().any(|c| c == call_id) {
            return;
        }
        if self.completed_tool_ids.len() >= MAX_COMPLETED_TOOL_IDS {
            self.completed_tool_ids.pop_front();
        }
        self.completed_tool_ids.push_back(call_id.to_string());
    }

    fn clear_matching_approvals(
        &mut self,
        call_id: Option<&str>,
        turn_id: Option<&str>,
        tool_name: Option<&str>,
    ) {
        let effective_turn = turn_id.or(self.current_turn_id.as_deref());
        self.approval_notices.retain(|_, notice| {
            if let (Some(cid), Some(ncid)) = (call_id, notice.call_id.as_deref()) {
                if cid == ncid {
                    return false;
                }
            }
            if notice.call_id.is_none() {
                if let (Some(tn), Some(ntn)) = (tool_name, notice.tool_name.as_deref()) {
                    if tn == ntn {
                        let turn_matches = match (effective_turn, notice.turn_id.as_deref()) {
                            (Some(a), Some(b)) => a == b,
                            (None, None) => true,
                            _ => false,
                        };
                        if turn_matches {
                            return false;
                        }
                    }
                }
            }
            true
        });
    }

    pub fn display_state(&self, now: Instant) -> AgentDisplayState {
        if self.degraded {
            return AgentDisplayState::SyncDegraded;
        }
        let is_active_phase = !self.approval_notices.is_empty()
            || !self.active_tools.is_empty()
            || matches!(
                self.phase,
                SessionPhase::Thinking
                    | SessionPhase::InvocationEnded
                    | SessionPhase::BackgroundBusy
            );
        if is_active_phase
            && now.saturating_duration_since(self.last_event_at)
                >= Duration::from_secs(STALE_TTL_SECS)
        {
            return AgentDisplayState::Stale;
        }
        if !self.approval_notices.is_empty() {
            return AgentDisplayState::ApprovalRequested;
        }
        if !self.active_tools.is_empty() {
            return AgentDisplayState::RunningTool;
        }
        match self.phase {
            SessionPhase::Thinking => AgentDisplayState::Thinking,
            SessionPhase::InvocationEnded => AgentDisplayState::StepDone,
            SessionPhase::BackgroundBusy => AgentDisplayState::BackgroundBusy,
            SessionPhase::Interrupted(at) => {
                if now.saturating_duration_since(at) < Duration::from_secs(VISUAL_HOLD_SECS) {
                    AgentDisplayState::Interrupted
                } else {
                    AgentDisplayState::Idle
                }
            }
            SessionPhase::Error(at) => {
                if now.saturating_duration_since(at) < Duration::from_secs(VISUAL_HOLD_SECS) {
                    AgentDisplayState::Error
                } else {
                    AgentDisplayState::Idle
                }
            }
            SessionPhase::Idle => AgentDisplayState::Idle,
            SessionPhase::Unknown => AgentDisplayState::Unknown,
        }
    }
}

#[derive(Debug, Default)]
pub struct AgentSnapshot {
    pub sessions: HashMap<String, SessionState>,
    pub had_any_event: bool,
    pub global_degraded: bool,
    pub ignored_late_stops: u64,
    pub overflow_events: u64,
}

impl AgentSnapshot {
    pub fn display_state(&self, now: Instant) -> AgentDisplayState {
        if self.global_degraded {
            return AgentDisplayState::SyncDegraded;
        }
        if self.sessions.is_empty() {
            return if self.had_any_event {
                AgentDisplayState::Idle
            } else {
                AgentDisplayState::Unknown
            };
        }
        self.sessions
            .values()
            .map(|s| s.display_state(now))
            .max()
            .unwrap_or(AgentDisplayState::Unknown)
    }

    pub fn active_tool_count(&self) -> usize {
        self.sessions.values().map(|s| s.active_tools.len()).sum()
    }

    fn ensure_session(&mut self, session_id: &str, now: Instant) -> &mut SessionState {
        if !self.sessions.contains_key(session_id) && self.sessions.len() >= MAX_SESSIONS_PER_AGENT
        {
            if let Some(oldest_key) = self
                .sessions
                .iter()
                .min_by_key(|(_, s)| s.last_event_at)
                .map(|(k, _)| k.clone())
            {
                self.sessions.remove(&oldest_key);
            }
            self.global_degraded = true;
        }
        self.sessions
            .entry(session_id.to_string())
            .or_insert_with(|| SessionState::new(session_id.to_string(), now))
    }

    /// Marks overflow loss without guessing recovery from 10s silence or other sessions' Stop.
    pub fn mark_queue_overflow(&mut self, affected_session_id: Option<&str>, now: Instant) {
        self.overflow_events += 1;
        match affected_session_id {
            Some(sid) => {
                let s = self.ensure_session(sid, now);
                s.active_tools.clear();
                s.approval_notices.clear();
                s.phase = SessionPhase::Unknown;
                s.degraded = true;
                s.last_event_at = now;
            }
            None => {
                // Unknown affected session: wipe all session runtime snapshots so stale tools never resurface.
                self.sessions.clear();
                self.global_degraded = true;
            }
        }
    }

    pub fn apply_event(&mut self, ev: &NormalizedHookEvent, now: Instant) {
        self.had_any_event = true;

        if ev.source == HookSource::Codex && ev.event == "SessionEnd" {
            self.sessions.remove(&ev.session_id);
            if self.global_degraded {
                self.global_degraded = false;
            }
            return;
        }

        let s = self.ensure_session(&ev.session_id, now);
        s.last_event_at = now;
        if let Some(p) = &ev.project {
            s.project = Some(p.clone());
        }
        if let Some(v) = ev.invocation_num {
            s.last_invocation_num = Some(v);
        }
        if let Some(v) = ev.execution_num {
            s.last_execution_num = Some(v);
        }
        if let Some(v) = ev.step_idx {
            s.last_step_idx = Some(v);
        }

        match ev.event.as_str() {
            "SessionStart" => {
                s.active_tools.clear();
                s.completed_tool_ids.clear();
                s.approval_notices.clear();
                s.retire_current_turn();
                s.phase = SessionPhase::Idle;
                s.degraded = false;
                self.global_degraded = false;
            }
            "UserPromptSubmit" | "PreInvocation" => {
                if ev.source == HookSource::Codex {
                    match ev.turn_id.as_deref() {
                        Some(new_tid) => {
                            if s.current_turn_id.as_deref() != Some(new_tid) {
                                s.retire_current_turn();
                                s.current_turn_id = Some(new_tid.to_string());
                            }
                        }
                        None => {
                            // Even without a new turn_id, any previous explicit turn is now superseded.
                            s.retire_current_turn();
                        }
                    }
                }
                s.phase = SessionPhase::Thinking;
            }
            "PreToolUse" => {
                let tool_name = ev
                    .tool_name
                    .clone()
                    .unwrap_or_else(|| "tool".to_string());
                let call_id = ev
                    .call_id
                    .clone()
                    .unwrap_or_else(|| format!("anon:{}", tool_name));

                if ev.source == HookSource::Codex {
                    if let Some(tid) = ev.turn_id.as_deref() {
                        if s.current_turn_id.is_none()
                            && !s.retired_turns.iter().any(|t| t == tid)
                        {
                            s.current_turn_id = Some(tid.to_string());
                        }
                    }
                }

                s.clear_matching_approvals(
                    ev.call_id.as_deref(),
                    ev.turn_id.as_deref(),
                    Some(tool_name.as_str()),
                );

                if !s.completed_tool_ids.iter().any(|c| c == &call_id) {
                    if s.active_tools.len() >= MAX_ACTIVE_TOOLS && !s.active_tools.contains_key(&call_id) {
                        s.degraded = true;
                    } else {
                        s.active_tools.insert(
                            call_id.clone(),
                            ActiveTool {
                                call_id,
                                tool_name,
                                started_at: now,
                            },
                        );
                    }
                }

                if matches!(
                    s.phase,
                    SessionPhase::Unknown | SessionPhase::Idle | SessionPhase::InvocationEnded
                ) {
                    s.phase = SessionPhase::Thinking;
                }
            }
            "PostToolUse" => {
                let tool_name = ev.tool_name.as_deref();
                let call_id = ev
                    .call_id
                    .clone()
                    .unwrap_or_else(|| format!("anon:{}", tool_name.unwrap_or("tool")));

                s.active_tools.remove(&call_id);
                s.record_completed_tool(&call_id);
                s.clear_matching_approvals(ev.call_id.as_deref(), ev.turn_id.as_deref(), tool_name);
            }
            "PostInvocation" if ev.source == HookSource::Antigravity => {
                s.phase = SessionPhase::InvocationEnded;
            }
            "PermissionRequest" if ev.source == HookSource::Codex => {
                let key = match ev.call_id.as_deref() {
                    Some(cid) => format!("cid:{cid}"),
                    None => format!(
                        "turn_tool:{}:{}",
                        ev.turn_id
                            .as_deref()
                            .or(s.current_turn_id.as_deref())
                            .unwrap_or(""),
                        ev.tool_name.as_deref().unwrap_or("")
                    ),
                };
                if s.approval_notices.len() >= MAX_APPROVAL_NOTICES
                    && !s.approval_notices.contains_key(&key)
                {
                    if let Some(oldest_k) = s
                        .approval_notices
                        .iter()
                        .min_by_key(|(_, n)| n.requested_at)
                        .map(|(k, _)| k.clone())
                    {
                        s.approval_notices.remove(&oldest_k);
                    }
                    s.degraded = true;
                }
                s.approval_notices.insert(
                    key.clone(),
                    ApprovalNotice {
                        key,
                        call_id: ev.call_id.clone(),
                        turn_id: ev.turn_id.clone().or_else(|| s.current_turn_id.clone()),
                        tool_name: ev.tool_name.clone(),
                        requested_at: now,
                    },
                );
            }
            "Interrupt" if ev.source == HookSource::Codex => {
                let turn_stale = match (ev.turn_id.as_deref(), s.current_turn_id.as_deref()) {
                    (Some(ev_tid), Some(curr_tid)) => ev_tid != curr_tid,
                    (Some(ev_tid), None) => s.retired_turns.iter().any(|t| t == ev_tid),
                    _ => false,
                };
                if !turn_stale {
                    s.active_tools.clear();
                    s.approval_notices.clear();
                    s.retire_current_turn();
                    s.phase = SessionPhase::Interrupted(now);
                }
            }
            "Stop" => {
                if ev.source == HookSource::Codex {
                    let is_stale_turn = match ev.turn_id.as_deref() {
                        Some(stop_tid) => {
                            s.retired_turns.iter().any(|t| t == stop_tid)
                                || matches!(s.current_turn_id.as_deref(), Some(curr) if curr != stop_tid)
                        }
                        None => false,
                    };
                    if is_stale_turn {
                        self.ignored_late_stops += 1;
                        return;
                    }
                    s.active_tools.clear();
                    s.approval_notices.clear();
                    s.retire_current_turn();
                    if ev.has_error {
                        s.phase = SessionPhase::Error(now);
                    } else if ev.termination_reason.as_deref() == Some("USER_CANCELED") {
                        s.phase = SessionPhase::Interrupted(now);
                    } else {
                        // Codex normal Stop has no fullyIdle; it directly ends the turn into Idle.
                        s.phase = SessionPhase::Idle;
                        s.degraded = false;
                        self.global_degraded = false;
                    }
                } else {
                    // Antigravity: no cross-event turn_id exists (invocationNum/executionNum/stepIdx are distinct layers).
                    s.active_tools.clear();
                    s.approval_notices.clear();
                    match ev.termination_reason.as_deref() {
                        Some("USER_CANCELED") => {
                            s.phase = SessionPhase::Interrupted(now);
                        }
                        Some("ERROR") => {
                            s.phase = SessionPhase::Error(now);
                        }
                        _ if ev.has_error => {
                            s.phase = SessionPhase::Error(now);
                        }
                        _ => match ev.fully_idle {
                            Some(false) => {
                                s.phase = SessionPhase::BackgroundBusy;
                            }
                            Some(true) | None => {
                                s.phase = SessionPhase::Idle;
                                s.degraded = false;
                                self.global_degraded = false;
                            }
                        },
                    }
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgentRenderSummary {
    pub display_state: AgentDisplayState,
    pub primary_tool: Option<String>,
    pub active_tool_count: usize,
    pub approval_tool: Option<String>,
    pub project: Option<String>,
    pub active_sessions: usize,
    pub secs_since_event: Option<u64>,
}

impl AgentSnapshot {
    pub fn render_summary(&self, now: Instant) -> AgentRenderSummary {
        let display_state = self.display_state(now);
        let active_tool_count = self.active_tool_count();
        let active_sessions = self.sessions.len();

        // Pick most representative session: highest display_state, tie-break by latest event
        let best_session = self.sessions.values().max_by_key(|s| {
            (
                s.display_state(now),
                s.last_event_at,
            )
        });

        let primary_tool = best_session
            .and_then(|s| s.active_tools.values().max_by_key(|t| t.started_at))
            .map(|t| t.tool_name.clone())
            .or_else(|| {
                self.sessions
                    .values()
                    .flat_map(|s| s.active_tools.values())
                    .max_by_key(|t| t.started_at)
                    .map(|t| t.tool_name.clone())
            });

        let approval_tool = best_session
            .and_then(|s| s.approval_notices.values().max_by_key(|n| n.requested_at))
            .and_then(|n| n.tool_name.clone())
            .or_else(|| {
                self.sessions
                    .values()
                    .flat_map(|s| s.approval_notices.values())
                    .max_by_key(|n| n.requested_at)
                    .and_then(|n| n.tool_name.clone())
            });

        let project = best_session
            .and_then(|s| s.project.clone())
            .or_else(|| {
                self.sessions
                    .values()
                    .max_by_key(|s| s.last_event_at)
                    .and_then(|s| s.project.clone())
            });

        let secs_since_event = self
            .sessions
            .values()
            .map(|s| s.last_event_at)
            .max()
            .map(|t| now.saturating_duration_since(t).as_secs());

        AgentRenderSummary {
            display_state,
            primary_tool,
            active_tool_count,
            approval_tool,
            project,
            active_sessions,
            secs_since_event,
        }
    }
}

#[derive(Debug, Default)]
pub struct MonitorState {
    pub codex: AgentSnapshot,
    pub antigravity: AgentSnapshot,
}

impl MonitorState {
    pub fn apply_event(&mut self, ev: &NormalizedHookEvent, now: Instant) {
        match ev.source {
            HookSource::Codex => self.codex.apply_event(ev, now),
            HookSource::Antigravity => self.antigravity.apply_event(ev, now),
        }
    }

    pub fn mark_overflow(
        &mut self,
        source: HookSource,
        affected_session_id: Option<&str>,
        now: Instant,
    ) {
        match source {
            HookSource::Codex => self.codex.mark_queue_overflow(affected_session_id, now),
            HookSource::Antigravity => self
                .antigravity
                .mark_queue_overflow(affected_session_id, now),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_event(
        source: HookSource,
        event: &str,
        session_id: &str,
    ) -> NormalizedHookEvent {
        NormalizedHookEvent {
            source,
            event: event.to_string(),
            session_id: session_id.to_string(),
            call_id: None,
            tool_name: None,
            project: Some("AOOSTAR-X".to_string()),
            turn_id: None,
            invocation_num: None,
            execution_num: None,
            step_idx: None,
            continuation_active: None,
            fully_idle: None,
            termination_reason: None,
            has_error: false,
            client_ts_ms: 0,
        }
    }

    #[test]
    fn test_concurrent_tools_and_tombstone_out_of_order() {
        let t0 = Instant::now();
        let mut snap = AgentSnapshot::default();

        let mut pre_a = mk_event(HookSource::Antigravity, "PreToolUse", "s1");
        pre_a.call_id = Some("call_A".into());
        pre_a.tool_name = Some("read_file".into());

        let mut pre_b = mk_event(HookSource::Antigravity, "PreToolUse", "s1");
        pre_b.call_id = Some("call_B".into());
        pre_b.tool_name = Some("run_command".into());

        let mut post_a = mk_event(HookSource::Antigravity, "PostToolUse", "s1");
        post_a.call_id = Some("call_A".into());
        post_a.tool_name = Some("read_file".into());

        // Sequence 1a: Pre(A) -> Pre(B) -> Post(A) => still RunningTool because B active
        snap.apply_event(&pre_a, t0);
        snap.apply_event(&pre_b, t0);
        snap.apply_event(&post_a, t0);
        assert_eq!(snap.display_state(t0), AgentDisplayState::RunningTool);
        assert_eq!(snap.active_tool_count(), 1);

        // Sequence 1b: Post(C) before Pre(C) => tombstone suppresses late Pre(C)
        let mut post_c = mk_event(HookSource::Antigravity, "PostToolUse", "s1");
        post_c.call_id = Some("call_C".into());
        post_c.tool_name = Some("grep".into());
        let mut pre_c = mk_event(HookSource::Antigravity, "PreToolUse", "s1");
        pre_c.call_id = Some("call_C".into());
        pre_c.tool_name = Some("grep".into());
        snap.apply_event(&post_c, t0);
        snap.apply_event(&pre_c, t0);
        assert_eq!(snap.active_tool_count(), 1); // only B remains
    }

    #[test]
    fn test_codex_late_stop_ignored_when_newer_turn_running() {
        let t0 = Instant::now();
        let mut snap = AgentSnapshot::default();

        let mut u1 = mk_event(HookSource::Codex, "UserPromptSubmit", "c1");
        u1.turn_id = Some("turn-1".into());
        snap.apply_event(&u1, t0);

        let mut u2 = mk_event(HookSource::Codex, "UserPromptSubmit", "c1");
        u2.turn_id = Some("turn-2".into());
        snap.apply_event(&u2, t0);

        let mut pre2 = mk_event(HookSource::Codex, "PreToolUse", "c1");
        pre2.turn_id = Some("turn-2".into());
        pre2.call_id = Some("call_2".into());
        pre2.tool_name = Some("shell".into());
        snap.apply_event(&pre2, t0);

        // Late Stop from turn-1 must be ignored
        let mut stop1 = mk_event(HookSource::Codex, "Stop", "c1");
        stop1.turn_id = Some("turn-1".into());
        snap.apply_event(&stop1, t0);
        assert_eq!(snap.display_state(t0), AgentDisplayState::RunningTool);
        assert_eq!(snap.ignored_late_stops, 1);

        // Valid Stop from turn-2 ends Codex turn into Idle even without fullyIdle
        let mut stop2 = mk_event(HookSource::Codex, "Stop", "c1");
        stop2.turn_id = Some("turn-2".into());
        snap.apply_event(&stop2, t0);
        assert_eq!(snap.display_state(t0), AgentDisplayState::Idle);
    }

    #[test]
    fn test_overflow_degraded_does_not_leak_residual_running_tool() {
        let t0 = Instant::now();
        let mut snap = AgentSnapshot::default();

        let mut pre_a = mk_event(HookSource::Codex, "PreToolUse", "sess-A");
        pre_a.call_id = Some("c1".into());
        pre_a.tool_name = Some("exec".into());
        snap.apply_event(&pre_a, t0);
        assert_eq!(snap.display_state(t0), AgentDisplayState::RunningTool);

        // Queue overflow affects sess-A
        snap.mark_queue_overflow(Some("sess-A"), t0);
        assert_eq!(snap.display_state(t0), AgentDisplayState::SyncDegraded);

        // 10s+ and 30s+ silence must NOT restore or expose residual RunningTool
        let t15 = t0 + Duration::from_secs(15);
        let t35 = t0 + Duration::from_secs(35);
        assert_eq!(snap.display_state(t15), AgentDisplayState::SyncDegraded);
        assert_eq!(snap.display_state(t35), AgentDisplayState::SyncDegraded);

        // Another session's Stop must NOT recover sess-A
        let stop_b = mk_event(HookSource::Codex, "Stop", "sess-B");
        snap.apply_event(&stop_b, t35);
        assert_eq!(snap.display_state(t35), AgentDisplayState::SyncDegraded);

        // Only sess-A's own trusted reset recovers cleanly to Idle with 0 active tools
        let stop_a = mk_event(HookSource::Codex, "Stop", "sess-A");
        snap.apply_event(&stop_a, t35);
        assert_eq!(snap.display_state(t35), AgentDisplayState::Idle);
        assert_eq!(snap.active_tool_count(), 0);
    }

    #[test]
    fn test_permission_request_not_cleared_by_unrelated_tool() {
        let t0 = Instant::now();
        let mut snap = AgentSnapshot::default();

        let mut perm = mk_event(HookSource::Codex, "PermissionRequest", "c1");
        perm.turn_id = Some("t1".into());
        perm.tool_name = Some("apply_patch".into());
        snap.apply_event(&perm, t0);
        assert_eq!(snap.display_state(t0), AgentDisplayState::ApprovalRequested);

        let mut other_pre = mk_event(HookSource::Codex, "PreToolUse", "c1");
        other_pre.turn_id = Some("t1".into());
        other_pre.call_id = Some("c_read".into());
        other_pre.tool_name = Some("read_file".into());
        snap.apply_event(&other_pre, t0);
        // Unrelated tool must NOT clear approval_notices
        assert_eq!(snap.display_state(t0), AgentDisplayState::ApprovalRequested);

        let mut same_post = mk_event(HookSource::Codex, "PostToolUse", "c1");
        same_post.turn_id = Some("t1".into());
        same_post.call_id = Some("c_patch".into());
        same_post.tool_name = Some("apply_patch".into());
        snap.apply_event(&same_post, t0);
        // Same tool clears notice; c_read is still running
        assert_eq!(snap.display_state(t0), AgentDisplayState::RunningTool);
    }

    #[test]
    fn test_antigravity_step_done_and_counters_separate() {
        let t0 = Instant::now();
        let mut snap = AgentSnapshot::default();

        let mut pre_inv = mk_event(HookSource::Antigravity, "PreInvocation", "ag1");
        pre_inv.invocation_num = Some(1);
        snap.apply_event(&pre_inv, t0);
        assert_eq!(snap.display_state(t0), AgentDisplayState::Thinking);

        let mut post_inv = mk_event(HookSource::Antigravity, "PostInvocation", "ag1");
        post_inv.invocation_num = Some(1);
        snap.apply_event(&post_inv, t0);
        assert_eq!(snap.display_state(t0), AgentDisplayState::StepDone);

        let mut stop_bg = mk_event(HookSource::Antigravity, "Stop", "ag1");
        stop_bg.execution_num = Some(0);
        stop_bg.fully_idle = Some(false);
        stop_bg.termination_reason = Some("NO_TOOL_CALL".into());
        snap.apply_event(&stop_bg, t0);
        assert_eq!(snap.display_state(t0), AgentDisplayState::BackgroundBusy);

        let mut stop_idle = mk_event(HookSource::Antigravity, "Stop", "ag1");
        stop_idle.execution_num = Some(1);
        stop_idle.fully_idle = Some(true);
        stop_idle.termination_reason = Some("NO_TOOL_CALL".into());
        snap.apply_event(&stop_idle, t0);
        assert_eq!(snap.display_state(t0), AgentDisplayState::Idle);
    }

    #[test]
    fn test_real_codex_sample_two_turns_and_late_stop() {
        use crate::hook_contract::parse_hook_payload;

        let t0 = Instant::now();
        let mut st = MonitorState::default();

        let payloads = [
            (
                "SessionStart",
                br#"{"cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-codex-test","hook_event_name":"SessionStart","model":"gpt-6.2-sol","permission_mode":"default","session_id":"01a253d4-1cd5-7b31-ae37-17f2fdd8e65b","source":"startup","transcript_path":"C:\\tmp\\t.jsonl"}"#.as_slice(),
            ),
            (
                "UserPromptSubmit",
                br#"{"cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-codex-test","hook_event_name":"UserPromptSubmit","model":"gpt-6.2-sol","permission_mode":"default","prompt":"turn 1","session_id":"01a253d4-1cd5-7b31-ae37-17f2fdd8e65b","transcript_path":"C:\\tmp\\t.jsonl","turn_id":"turn-aaa111"}"#.as_slice(),
            ),
            (
                "UserPromptSubmit",
                br#"{"cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-codex-test","hook_event_name":"UserPromptSubmit","model":"gpt-6.2-sol","permission_mode":"default","prompt":"turn 2","session_id":"01a253d4-1cd5-7b31-ae37-17f2fdd8e65b","transcript_path":"C:\\tmp\\t.jsonl","turn_id":"turn-54e9d6"}"#.as_slice(),
            ),
            (
                "PreToolUse",
                br#"{"cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-codex-test","hook_event_name":"PreToolUse","model":"gpt-6.2-sol","permission_mode":"default","session_id":"01a253d4-1cd5-7b31-ae37-17f2fdd8e65b","tool_input":{"command":"echo ok"},"tool_name":"Bash","tool_use_id":"call_85fdb6","transcript_path":"C:\\tmp\\t.jsonl","turn_id":"turn-54e9d6"}"#.as_slice(),
            ),
            // Late Stop from Turn 1 (note: Codex Stop has NO fullyIdle)
            (
                "Stop",
                br#"{"cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-codex-test","hook_event_name":"Stop","last_assistant_message":"turn1 done","model":"gpt-6.2-sol","permission_mode":"default","session_id":"01a253d4-1cd5-7b31-ae37-17f2fdd8e65b","stop_hook_active":false,"transcript_path":"C:\\tmp\\t.jsonl","turn_id":"turn-aaa111"}"#.as_slice(),
            ),
        ];

        for (cli_ev, raw) in payloads {
            let parsed = parse_hook_payload(HookSource::Codex, cli_ev, raw, None, false);
            let ev = parsed.event.expect("valid codex sample");
            st.apply_event(&ev, t0);
        }

        // Turn 1 late Stop was ignored; Turn 2 Bash tool remains RunningTool
        assert_eq!(st.codex.display_state(t0), AgentDisplayState::RunningTool);
        assert_eq!(st.codex.ignored_late_stops, 1);

        // Turn 2 PostToolUse -> Stop (no fullyIdle) -> SessionEnd
        let tail_payloads = [
            (
                "PostToolUse",
                br#"{"cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-codex-test","hook_event_name":"PostToolUse","model":"gpt-6.2-sol","permission_mode":"default","session_id":"01a253d4-1cd5-7b31-ae37-17f2fdd8e65b","tool_input":{"command":"echo ok"},"tool_name":"Bash","tool_response":"ok","tool_use_id":"call_85fdb6","transcript_path":"C:\\tmp\\t.jsonl","turn_id":"turn-54e9d6"}"#.as_slice(),
            ),
            (
                "Stop",
                br#"{"cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-codex-test","hook_event_name":"Stop","last_assistant_message":"DONE","model":"gpt-6.2-sol","permission_mode":"default","session_id":"01a253d4-1cd5-7b31-ae37-17f2fdd8e65b","stop_hook_active":false,"transcript_path":"C:\\tmp\\t.jsonl","turn_id":"turn-54e9d6"}"#.as_slice(),
            ),
        ];
        for (cli_ev, raw) in tail_payloads {
            let ev = parse_hook_payload(HookSource::Codex, cli_ev, raw, None, false)
                .event
                .unwrap();
            st.apply_event(&ev, t0);
        }
        assert_eq!(st.codex.display_state(t0), AgentDisplayState::Idle);

        let end_ev = parse_hook_payload(
            HookSource::Codex,
            "SessionEnd",
            br#"{"cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-codex-test","hook_event_name":"SessionEnd","reason":"completed","session_id":"01a253d4-1cd5-7b31-ae37-17f2fdd8e65b","transcript_path":"C:\\tmp\\t.jsonl"}"#,
            None,
            false,
        )
        .event
        .unwrap();
        st.apply_event(&end_ev, t0);
        assert_eq!(st.codex.display_state(t0), AgentDisplayState::Idle);
    }

    #[test]
    fn test_real_antigravity_sample_two_turns_and_observable_boundary() {
        use crate::hook_contract::parse_hook_payload;

        let t0 = Instant::now();
        let mut st = MonitorState::default();

        // Real Antigravity payload shapes captured from agy 1.5.25
        let turn1 = [
            (
                "SessionStart",
                br#"{"artifactDirectoryPath":"C:\\tmp\\art","conversationId":"conv-ag-1375c1d8","cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test","hookEventName":"SessionStart","lastUserInput":"turn 1","modelName":"auto","rootConversationId":"conv-ag-1375c1d8","transcriptPath":"C:\\tmp\\t.jsonl","workspacePaths":["C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test"]}"#.as_slice(),
            ),
            (
                "PreInvocation",
                br#"{"artifactDirectoryPath":"C:\\tmp\\art","conversationId":"conv-ag-1375c1d8","cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test","hookEventName":"PreInvocation","initialNumSteps":1,"invocationNum":0,"lastUserInput":"turn 1","modelName":"auto","rootConversationId":"conv-ag-1375c1d8","transcriptPath":"C:\\tmp\\t.jsonl","workspacePaths":["C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test"]}"#.as_slice(),
            ),
            (
                "PreToolUse",
                br#"{"artifactDirectoryPath":"C:\\tmp\\art","conversationId":"conv-ag-1375c1d8","cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test","hookEventName":"PreToolUse","lastUserInput":"turn 1","modelName":"auto","rootConversationId":"conv-ag-1375c1d8","stepIdx":2,"toolCall":{"args":{"CommandLine":"echo ok"},"id":"call_542779","name":"run_command"},"transcriptPath":"C:\\tmp\\t.jsonl","workspacePaths":["C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test"]}"#.as_slice(),
            ),
            (
                "PostToolUse",
                br#"{"artifactDirectoryPath":"C:\\tmp\\art","conversationId":"conv-ag-1375c1d8","cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test","error":"","hookEventName":"PostToolUse","lastUserInput":"turn 1","modelName":"auto","result":"ok","rootConversationId":"conv-ag-1375c1d8","stepIdx":2,"toolCall":{"args":{"CommandLine":"echo ok"},"id":"call_542779","name":"run_command"},"transcriptPath":"C:\\tmp\\t.jsonl","workspacePaths":["C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test"]}"#.as_slice(),
            ),
            (
                "PostInvocation",
                br#"{"artifactDirectoryPath":"C:\\tmp\\art","conversationId":"conv-ag-1375c1d8","cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test","hookEventName":"PostInvocation","initialNumSteps":1,"invocationNum":0,"lastUserInput":"turn 1","modelName":"auto","rootConversationId":"conv-ag-1375c1d8","transcriptPath":"C:\\tmp\\t.jsonl","workspacePaths":["C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test"]}"#.as_slice(),
            ),
        ];

        for (cli_ev, raw) in turn1 {
            let ev = parse_hook_payload(HookSource::Antigravity, cli_ev, raw, None, false)
                .event
                .expect("valid antigravity sample");
            assert!(ev.turn_id.is_none(), "Antigravity must never synthesize turn_id");
            st.apply_event(&ev, t0);
        }
        assert_eq!(st.antigravity.display_state(t0), AgentDisplayState::StepDone);

        let stop1 = parse_hook_payload(
            HookSource::Antigravity,
            "Stop",
            br#"{"artifactDirectoryPath":"C:\\tmp\\art","continuationActive":false,"conversationId":"conv-ag-1375c1d8","cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test","error":"","executionNum":0,"fullyIdle":true,"hookEventName":"Stop","lastUserInput":"turn 1","modelName":"auto","rootConversationId":"conv-ag-1375c1d8","terminationReason":"NO_TOOL_CALL","transcriptPath":"C:\\tmp\\t.jsonl","workspacePaths":["C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test"]}"#,
            None,
            false,
        )
        .event
        .unwrap();
        st.apply_event(&stop1, t0);
        assert_eq!(st.antigravity.display_state(t0), AgentDisplayState::Idle);

        // Turn 2 starts (PreInvocation invocationNum=1 -> PreToolUse stepIdx=5)
        let pre2 = parse_hook_payload(
            HookSource::Antigravity,
            "PreInvocation",
            br#"{"artifactDirectoryPath":"C:\\tmp\\art","conversationId":"conv-ag-1375c1d8","cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test","hookEventName":"PreInvocation","initialNumSteps":4,"invocationNum":1,"lastUserInput":"turn 2","modelName":"auto","rootConversationId":"conv-ag-1375c1d8","transcriptPath":"C:\\tmp\\t.jsonl","workspacePaths":["C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test"]}"#,
            None,
            false,
        )
        .event
        .unwrap();
        st.apply_event(&pre2, t0);
        assert_eq!(st.antigravity.display_state(t0), AgentDisplayState::Thinking);

        // Observable boundary: Antigravity has no cross-event turn_id, so counters remain separated
        // and any Stop delivered for the conversation transitions based on Stop fields rather than guessing turn_id.
        let s = st.antigravity.sessions.get("conv-ag-1375c1d8").unwrap();
        assert_eq!(s.last_invocation_num, Some(1));
        assert_eq!(s.last_execution_num, Some(0));
        assert_eq!(s.last_step_idx, Some(2));
        assert!(s.current_turn_id.is_none());

        let late_or_curr_stop = parse_hook_payload(
            HookSource::Antigravity,
            "Stop",
            br#"{"artifactDirectoryPath":"C:\\tmp\\art","continuationActive":false,"conversationId":"conv-ag-1375c1d8","cwd":"C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test","error":"","executionNum":0,"fullyIdle":true,"hookEventName":"Stop","lastUserInput":"turn 2","modelName":"auto","rootConversationId":"conv-ag-1375c1d8","terminationReason":"NO_TOOL_CALL","transcriptPath":"C:\\tmp\\t.jsonl","workspacePaths":["C:\\WorkSpace\\AOOSTAR-X\\proto-ag-test"]}"#,
            None,
            false,
        )
        .event
        .unwrap();
        st.apply_event(&late_or_curr_stop, t0);
        assert_eq!(st.antigravity.display_state(t0), AgentDisplayState::Idle);
    }
}
