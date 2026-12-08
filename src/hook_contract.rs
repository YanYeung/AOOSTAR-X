use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

pub const MAX_UDP_PACKET_BYTES: usize = 4096;
pub const MAX_SENDER_UDP_BYTES: usize = 1024;
pub const MAX_ID_BYTES: usize = 128;
pub const MAX_LABEL_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookSource {
    Codex,
    Antigravity,
}

impl HookSource {
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "codex" => Some(Self::Codex),
            "antigravity" | "agy" => Some(Self::Antigravity),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdoutVariant {
    Allow,
    Ask,
    Empty,
}

impl StdoutVariant {
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "allow" => Some(Self::Allow),
            "ask" => Some(Self::Ask),
            "empty" | "{}" => Some(Self::Empty),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StdoutPolicy {
    pub ag_pre_tool: StdoutVariant,
    pub ag_stop: StdoutVariant,
}

impl Default for StdoutPolicy {
    fn default() -> Self {
        Self {
            ag_pre_tool: StdoutVariant::Allow,
            ag_stop: StdoutVariant::Allow,
        }
    }
}

/// Unified stdout contract shared by normal, empty-stdin, malformed-JSON, and timeout paths.
pub fn safe_stdout_for(source: HookSource, event: &str, policy: StdoutPolicy) -> &'static str {
    match source {
        HookSource::Codex => "{}",
        HookSource::Antigravity => match event {
            "PreToolUse" => match policy.ag_pre_tool {
                StdoutVariant::Allow => r#"{"decision":"allow"}"#,
                StdoutVariant::Ask => r#"{"decision":"ask"}"#,
                StdoutVariant::Empty => "{}",
            },
            "Stop" => match policy.ag_stop {
                StdoutVariant::Allow => r#"{"decision":"allow"}"#,
                StdoutVariant::Ask => r#"{"decision":"ask"}"#,
                StdoutVariant::Empty => "{}",
            },
            _ => "{}",
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedHookEvent {
    pub source: HookSource,
    pub event: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Codex-only explicit turn/request identifier. Never populated from Antigravity counters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// Antigravity-only hierarchical counters (kept strictly separate).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invocation_num: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_num: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_idx: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation_active: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fully_idle: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub termination_reason: Option<String>,
    #[serde(default)]
    pub has_error: bool,
    #[serde(default)]
    pub client_ts_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseStatus {
    Ok,
    EmptyInput,
    InvalidJson,
    NotJsonObject,
    MissingSessionId,
    Timeout,
}

impl ParseStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::EmptyInput => "empty_input",
            Self::InvalidJson => "invalid_json",
            Self::NotJsonObject => "not_json_object",
            Self::MissingSessionId => "missing_session_id",
            Self::Timeout => "timeout",
        }
    }
}

pub struct ParsedHookOutput {
    pub event: Option<NormalizedHookEvent>,
    pub status: ParseStatus,
    pub redacted_json: String,
}

fn non_empty_str<'a>(obj: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn basename_of(path_str: &str) -> Option<String> {
    let trimmed = path_str.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| truncate_utf8(s, MAX_LABEL_BYTES))
        .filter(|s| !s.is_empty())
}

fn value_has_error(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Number(n)) => n.as_i64() != Some(0),
    }
}

pub fn fnv1a_hex8(input: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for b in input.as_bytes() {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{hash:08x}")
}

fn tail_chars(input: &str, max_chars: usize) -> String {
    let chars: Vec<char> = input.chars().collect();
    if chars.len() <= max_chars {
        input.to_string()
    } else {
        chars[chars.len() - max_chars..].iter().collect()
    }
}

pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn parse_hook_payload(
    source: HookSource,
    cli_event: &str,
    raw: &[u8],
    env_ag_conv_id: Option<&str>,
    stdin_timed_out: bool,
) -> ParsedHookOutput {
    let ts_ms = now_unix_ms();
    if stdin_timed_out {
        let redacted = serde_json::json!({
            "ts_ms": ts_ms,
            "source": source.as_str(),
            "cli_event": cli_event,
            "parse_status": ParseStatus::Timeout.as_str(),
            "stdin_bytes": raw.len(),
        })
        .to_string();
        return ParsedHookOutput {
            event: None,
            status: ParseStatus::Timeout,
            redacted_json: redacted,
        };
    }

    let trimmed = std::str::from_utf8(raw).unwrap_or("").trim();
    if trimmed.is_empty() {
        let redacted = serde_json::json!({
            "ts_ms": ts_ms,
            "source": source.as_str(),
            "cli_event": cli_event,
            "parse_status": ParseStatus::EmptyInput.as_str(),
            "stdin_bytes": raw.len(),
        })
        .to_string();
        return ParsedHookOutput {
            event: None,
            status: ParseStatus::EmptyInput,
            redacted_json: redacted,
        };
    }

    let val: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => {
            let redacted = serde_json::json!({
                "ts_ms": ts_ms,
                "source": source.as_str(),
                "cli_event": cli_event,
                "parse_status": ParseStatus::InvalidJson.as_str(),
                "stdin_bytes": raw.len(),
            })
            .to_string();
            return ParsedHookOutput {
                event: None,
                status: ParseStatus::InvalidJson,
                redacted_json: redacted,
            };
        }
    };

    let Some(obj) = val.as_object() else {
        let redacted = serde_json::json!({
            "ts_ms": ts_ms,
            "source": source.as_str(),
            "cli_event": cli_event,
            "parse_status": ParseStatus::NotJsonObject.as_str(),
            "stdin_bytes": raw.len(),
        })
        .to_string();
        return ParsedHookOutput {
            event: None,
            status: ParseStatus::NotJsonObject,
            redacted_json: redacted,
        };
    };

    let mut top_keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    top_keys.sort_unstable();

    let nested_keys = |key: &str| -> Option<Vec<&str>> {
        obj.get(key).and_then(|v| v.as_object()).map(|m| {
            let mut ks: Vec<&str> = m.keys().map(String::as_str).collect();
            ks.sort_unstable();
            ks
        })
    };

    let (ev_opt, status, parsed_event_name) = match source {
        HookSource::Antigravity => {
            let event_name = non_empty_str(obj, "hookEventName")
                .unwrap_or(cli_event)
                .to_string();
            let event_name = truncate_utf8(&event_name, MAX_LABEL_BYTES);

            let session_id = non_empty_str(obj, "conversationId")
                .or_else(|| env_ag_conv_id.map(str::trim).filter(|s| !s.is_empty()))
                .map(|s| truncate_utf8(s, MAX_ID_BYTES));

            let tool_call = obj.get("toolCall").and_then(|v| v.as_object());
            let call_id = tool_call
                .and_then(|tc| non_empty_str(tc, "id"))
                .map(|s| truncate_utf8(s, MAX_ID_BYTES));
            let tool_name = tool_call
                .and_then(|tc| non_empty_str(tc, "name"))
                .map(|s| truncate_utf8(s, MAX_LABEL_BYTES));

            let invocation_num = obj.get("invocationNum").and_then(|v| v.as_u64());
            let execution_num = obj.get("executionNum").and_then(|v| v.as_u64());
            let step_idx = obj.get("stepIdx").and_then(|v| v.as_u64());
            let continuation_active = obj.get("continuationActive").and_then(|v| v.as_bool());
            let fully_idle = obj.get("fullyIdle").and_then(|v| v.as_bool());
            let termination_reason = non_empty_str(obj, "terminationReason")
                .map(|s| truncate_utf8(s, MAX_LABEL_BYTES));
            let has_error = value_has_error(obj.get("error"));

            let project = non_empty_str(obj, "cwd")
                .and_then(basename_of)
                .or_else(|| {
                    obj.get("workspacePaths")
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .and_then(|v| v.as_str())
                        .and_then(basename_of)
                });

            match session_id {
                Some(sid) => (
                    Some(NormalizedHookEvent {
                        source,
                        event: event_name.clone(),
                        session_id: sid,
                        call_id,
                        tool_name,
                        project,
                        turn_id: None, // Never synthesize turn_id from Antigravity counters
                        invocation_num,
                        execution_num,
                        step_idx,
                        continuation_active,
                        fully_idle,
                        termination_reason,
                        has_error,
                        client_ts_ms: ts_ms,
                    }),
                    ParseStatus::Ok,
                    event_name,
                ),
                None => (None, ParseStatus::MissingSessionId, event_name),
            }
        }
        HookSource::Codex => {
            let event_name = non_empty_str(obj, "hook_event_name")
                .or_else(|| non_empty_str(obj, "event"))
                .unwrap_or(cli_event)
                .to_string();
            let event_name = truncate_utf8(&event_name, MAX_LABEL_BYTES);

            let session_id = non_empty_str(obj, "session_id")
                .or_else(|| non_empty_str(obj, "thread_id"))
                .map(|s| truncate_utf8(s, MAX_ID_BYTES));

            let call_id = non_empty_str(obj, "tool_use_id")
                .or_else(|| non_empty_str(obj, "call_id"))
                .map(|s| truncate_utf8(s, MAX_ID_BYTES));

            let tool_name = non_empty_str(obj, "tool_name")
                .or_else(|| non_empty_str(obj, "tool"))
                .map(|s| truncate_utf8(s, MAX_LABEL_BYTES));

            let turn_id = non_empty_str(obj, "turn_id")
                .or_else(|| non_empty_str(obj, "request_id"))
                .map(|s| truncate_utf8(s, MAX_ID_BYTES));

            let has_error = value_has_error(obj.get("error"))
                || obj.get("is_error").and_then(|v| v.as_bool()) == Some(true);

            let project = non_empty_str(obj, "cwd").and_then(basename_of);

            match session_id {
                Some(sid) => (
                    Some(NormalizedHookEvent {
                        source,
                        event: event_name.clone(),
                        session_id: sid,
                        call_id,
                        tool_name,
                        project,
                        turn_id,
                        invocation_num: None,
                        execution_num: None,
                        step_idx: None,
                        continuation_active: None,
                        fully_idle: None,
                        termination_reason: None,
                        has_error,
                        client_ts_ms: ts_ms,
                    }),
                    ParseStatus::Ok,
                    event_name,
                ),
                None => (None, ParseStatus::MissingSessionId, event_name),
            }
        }
    };

    let redacted = serde_json::json!({
        "ts_ms": ts_ms,
        "source": source.as_str(),
        "cli_event": cli_event,
        "parsed_event": parsed_event_name,
        "parse_status": status.as_str(),
        "stdin_bytes": raw.len(),
        "top_keys": top_keys,
        "tool_call_keys": nested_keys("toolCall"),
        "tool_input_keys": nested_keys("tool_input"),
        "session_hash": ev_opt.as_ref().map(|e| fnv1a_hex8(&e.session_id)),
        "call_id_tail": ev_opt.as_ref().and_then(|e| e.call_id.as_deref()).map(|c| tail_chars(c, 6)),
        "turn_id_hash": ev_opt.as_ref().and_then(|e| e.turn_id.as_deref()).map(fnv1a_hex8),
        "turn_id_tail": ev_opt.as_ref().and_then(|e| e.turn_id.as_deref()).map(|t| tail_chars(t, 6)),
        "invocation_num": ev_opt.as_ref().and_then(|e| e.invocation_num),
        "execution_num": ev_opt.as_ref().and_then(|e| e.execution_num),
        "step_idx": ev_opt.as_ref().and_then(|e| e.step_idx),
        "continuation_active": ev_opt.as_ref().and_then(|e| e.continuation_active),
        "fully_idle": ev_opt.as_ref().and_then(|e| e.fully_idle),
        "termination_reason": ev_opt.as_ref().and_then(|e| e.termination_reason.as_deref()),
        "has_error": ev_opt.as_ref().map(|e| e.has_error).unwrap_or(false),
        "tool_name": ev_opt.as_ref().and_then(|e| e.tool_name.as_deref()),
        "project_basename": ev_opt.as_ref().and_then(|e| e.project.as_deref()),
    })
    .to_string();

    ParsedHookOutput {
        event: ev_opt,
        status,
        redacted_json: redacted,
    }
}

pub fn validate_udp_event(ev: &NormalizedHookEvent, raw_len: usize) -> bool {
    if raw_len > MAX_UDP_PACKET_BYTES {
        return false;
    }
    if ev.session_id.is_empty() || ev.session_id.len() > MAX_ID_BYTES {
        return false;
    }
    if ev.event.is_empty() || ev.event.len() > MAX_LABEL_BYTES {
        return false;
    }
    if let Some(cid) = &ev.call_id {
        if cid.len() > MAX_ID_BYTES {
            return false;
        }
    }
    if let Some(tid) = &ev.turn_id {
        if tid.len() > MAX_ID_BYTES {
            return false;
        }
    }
    if let Some(tn) = &ev.tool_name {
        if tn.len() > MAX_LABEL_BYTES {
            return false;
        }
    }
    if let Some(p) = &ev.project {
        if p.len() > MAX_LABEL_BYTES {
            return false;
        }
    }
    true
}
