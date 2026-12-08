use crate::agent_state::{AgentDisplayState, MonitorState};
use crate::config::EVENT_QUEUE_CAP;
use crate::hook_contract::{
    fnv1a_hex8, now_unix_ms, validate_udp_event, HookSource, NormalizedHookEvent,
    MAX_UDP_PACKET_BYTES,
};
use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::UdpSocket;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const QUEUE_CAPACITY: usize = EVENT_QUEUE_CAP;
const MAX_OVERFLOW_NOTICES: usize = 64;

#[derive(Debug, Clone)]
pub enum OverflowNotice {
    Session(HookSource, String),
    Global(HookSource),
}

#[derive(Default)]
struct OverflowMailbox {
    notices: VecDeque<OverflowNotice>,
    codex_global: bool,
    ag_global: bool,
}

impl OverflowMailbox {
    fn push(&mut self, source: HookSource, session_id: String) {
        let already_global = match source {
            HookSource::Codex => self.codex_global,
            HookSource::Antigravity => self.ag_global,
        };
        if already_global {
            return;
        }
        if self.notices.len() >= MAX_OVERFLOW_NOTICES {
            match source {
                HookSource::Codex => self.codex_global = true,
                HookSource::Antigravity => self.ag_global = true,
            }
            self.notices.retain(|n| match n {
                OverflowNotice::Session(s, _) | OverflowNotice::Global(s) => *s != source,
            });
            self.notices.push_back(OverflowNotice::Global(source));
            return;
        }
        let exists = self.notices.iter().any(|n| match n {
            OverflowNotice::Session(s, sid) => *s == source && sid == &session_id,
            OverflowNotice::Global(s) => *s == source,
        });
        if !exists {
            self.notices
                .push_back(OverflowNotice::Session(source, session_id));
        }
    }

    fn drain(&mut self) -> Vec<OverflowNotice> {
        self.codex_global = false;
        self.ag_global = false;
        self.notices.drain(..).collect()
    }
}

pub struct BoundedEventPipeline {
    tx: mpsc::SyncSender<NormalizedHookEvent>,
    overflow: Arc<(Mutex<OverflowMailbox>, Condvar)>,
    pub dropped_udp_events: AtomicU64,
    pub rejected_packets: AtomicU64,
}

impl BoundedEventPipeline {
    pub fn new() -> (Arc<Self>, mpsc::Receiver<NormalizedHookEvent>) {
        let (tx, rx) = mpsc::sync_channel::<NormalizedHookEvent>(QUEUE_CAPACITY);
        let pipe = Arc::new(Self {
            tx,
            overflow: Arc::new((Mutex::new(OverflowMailbox::default()), Condvar::new())),
            dropped_udp_events: AtomicU64::new(0),
            rejected_packets: AtomicU64::new(0),
        });
        (pipe, rx)
    }

    pub fn submit(&self, ev: NormalizedHookEvent) -> bool {
        let source = ev.source;
        let sid = ev.session_id.clone();
        match self.tx.try_send(ev) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) => {
                self.dropped_udp_events.fetch_add(1, Ordering::Relaxed);
                let (lock, cvar) = &*self.overflow;
                if let Ok(mut guard) = lock.lock() {
                    guard.push(source, sid);
                    cvar.notify_all();
                }
                false
            }
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        }
    }

    pub fn drain_overflows(&self) -> Vec<OverflowNotice> {
        let (lock, _) = &*self.overflow;
        if let Ok(mut guard) = lock.lock() {
            guard.drain()
        } else {
            Vec::new()
        }
    }
}

pub fn run_udp_receiver(udp_port: u16, log_path: Option<String>) -> Result<(), String> {
    let sock = UdpSocket::bind(("127.0.0.1", udp_port))
        .map_err(|e| format!("failed to bind 127.0.0.1:{udp_port}: {e}"))?;
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));

    println!(
        "[proto-hook-recv] listening on 127.0.0.1:{udp_port} (queue_cap={QUEUE_CAPACITY})"
    );
    let (pipeline, rx) = BoundedEventPipeline::new();
    let running = Arc::new(AtomicBool::new(true));

    let pipe_udp = Arc::clone(&pipeline);
    let run_udp = Arc::clone(&running);
    let udp_thread = std::thread::spawn(move || {
        let mut buf = [0u8; MAX_UDP_PACKET_BYTES + 256];
        while run_udp.load(Ordering::Relaxed) {
            match sock.recv_from(&mut buf) {
                Ok((n, _addr)) => {
                    if n > MAX_UDP_PACKET_BYTES {
                        pipe_udp.rejected_packets.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    match serde_json::from_slice::<NormalizedHookEvent>(&buf[..n]) {
                        Ok(ev) if validate_udp_event(&ev, n) => {
                            pipe_udp.submit(ev);
                        }
                        _ => {
                            pipe_udp.rejected_packets.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
    });

    let mut state = MonitorState::default();
    let mut last_codex = AgentDisplayState::Unknown;
    let mut last_ag = AgentDisplayState::Unknown;

    loop {
        let mut changed = false;
        let now = Instant::now();

        for notice in pipeline.drain_overflows() {
            match notice {
                OverflowNotice::Session(src, sid) => state.mark_overflow(src, Some(&sid), now),
                OverflowNotice::Global(src) => state.mark_overflow(src, None, now),
            }
            changed = true;
        }

        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(ev) => {
                let ts_ms = now_unix_ms();
                let sid_hash = fnv1a_hex8(&ev.session_id);
                state.apply_event(&ev, Instant::now());
                let line = serde_json::json!({
                    "ts_ms": ts_ms,
                    "source": ev.source.as_str(),
                    "event": ev.event,
                    "session_hash": sid_hash,
                    "call_id_tail": ev.call_id.as_deref().map(|s| s.chars().rev().take(6).collect::<String>().chars().rev().collect::<String>()),
                    "turn_id_hash": ev.turn_id.as_deref().map(fnv1a_hex8),
                    "invocation_num": ev.invocation_num,
                    "execution_num": ev.execution_num,
                    "step_idx": ev.step_idx,
                    "fully_idle": ev.fully_idle,
                    "termination_reason": ev.termination_reason,
                    "tool_name": ev.tool_name,
                    "project": ev.project,
                    "codex_state": state.codex.display_state(Instant::now()).as_str(),
                    "ag_state": state.antigravity.display_state(Instant::now()).as_str(),
                    "dropped_udp": pipeline.dropped_udp_events.load(Ordering::Relaxed),
                    "rejected_udp": pipeline.rejected_packets.load(Ordering::Relaxed),
                })
                .to_string();
                println!("{line}");
                if let Some(p) = log_path.as_deref() {
                    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
                        let _ = writeln!(f, "{line}");
                    }
                }
                changed = true;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if changed {
            let now2 = Instant::now();
            let c_disp = state.codex.display_state(now2);
            let a_disp = state.antigravity.display_state(now2);
            if c_disp != last_codex || a_disp != last_ag {
                println!(
                    "[state] codex={} (tools={}, sessions={}) | antigravity={} (tools={}, sessions={})",
                    c_disp.as_str(),
                    state.codex.active_tool_count(),
                    state.codex.sessions.len(),
                    a_disp.as_str(),
                    state.antigravity.active_tool_count(),
                    state.antigravity.sessions.len(),
                );
                last_codex = c_disp;
                last_ag = a_disp;
            }
        }
    }

    running.store(false, Ordering::Relaxed);
    let _ = udp_thread.join();
    Ok(())
}

fn percentile_sorted(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn mk_ev(source: HookSource, event: &str, sid: &str) -> NormalizedHookEvent {
    NormalizedHookEvent {
        source,
        event: event.to_string(),
        session_id: sid.to_string(),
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

pub fn run_selftest() -> Result<(), String> {
    println!("=== Phase 0 Prototype B Self-Test Suite ===");
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;

    // 1. Concurrent 2-session non-crosstalk
    {
        let t0 = Instant::now();
        let mut st = MonitorState::default();
        let mut s1_pre = mk_ev(HookSource::Codex, "PreToolUse", "codex-s1");
        s1_pre.call_id = Some("c1".into());
        s1_pre.tool_name = Some("shell".into());
        st.apply_event(&s1_pre, t0);

        let s2_start = mk_ev(HookSource::Codex, "SessionStart", "codex-s2");
        st.apply_event(&s2_start, t0);
        let s2_stop = mk_ev(HookSource::Codex, "Stop", "codex-s2");
        st.apply_event(&s2_stop, t0);

        assert_eq!(st.codex.display_state(t0), AgentDisplayState::RunningTool);
        assert_eq!(st.antigravity.display_state(t0), AgentDisplayState::Unknown);

        let s1_end = mk_ev(HookSource::Codex, "SessionEnd", "codex-s1");
        st.apply_event(&s1_end, t0);
        assert_eq!(st.codex.display_state(t0), AgentDisplayState::Idle);
        println!("[PASS] 1. Concurrent multi-session isolation & SessionEnd -> Idle");
    }

    // 2. Concurrent tools & out-of-order replay
    {
        let t0 = Instant::now();
        let mut st = MonitorState::default();
        let mut pre_a = mk_ev(HookSource::Antigravity, "PreToolUse", "ag-1");
        pre_a.call_id = Some("call_A".into());
        pre_a.tool_name = Some("read_file".into());
        let mut pre_b = mk_ev(HookSource::Antigravity, "PreToolUse", "ag-1");
        pre_b.call_id = Some("call_B".into());
        pre_b.tool_name = Some("run_command".into());
        let mut post_a = mk_ev(HookSource::Antigravity, "PostToolUse", "ag-1");
        post_a.call_id = Some("call_A".into());
        post_a.tool_name = Some("read_file".into());

        // Pre(B) arrives first, then Post(A) arrives before Pre(A)
        st.apply_event(&pre_b, t0);
        st.apply_event(&post_a, t0);
        st.apply_event(&pre_a, t0);
        assert_eq!(
            st.antigravity.display_state(t0),
            AgentDisplayState::RunningTool
        );
        assert_eq!(st.antigravity.active_tool_count(), 1);
        println!("[PASS] 2. Concurrent tool pairing & out-of-order tombstone");
    }

    // 3. Consecutive two turns + late Stop replay (Codex turn_id vs Antigravity separate counters)
    {
        let t0 = Instant::now();
        let mut st = MonitorState::default();
        // Codex: Turn 1 -> Turn 2 -> late Turn 1 Stop
        let mut c_t1 = mk_ev(HookSource::Codex, "UserPromptSubmit", "codex-turn");
        c_t1.turn_id = Some("turn-101".into());
        let mut c_t2 = mk_ev(HookSource::Codex, "UserPromptSubmit", "codex-turn");
        c_t2.turn_id = Some("turn-102".into());
        let mut c_pre2 = mk_ev(HookSource::Codex, "PreToolUse", "codex-turn");
        c_pre2.turn_id = Some("turn-102".into());
        c_pre2.call_id = Some("call-2".into());
        c_pre2.tool_name = Some("apply_patch".into());
        let mut c_late_stop1 = mk_ev(HookSource::Codex, "Stop", "codex-turn");
        c_late_stop1.turn_id = Some("turn-101".into());
        let mut c_stop2 = mk_ev(HookSource::Codex, "Stop", "codex-turn");
        c_stop2.turn_id = Some("turn-102".into());

        st.apply_event(&c_t1, t0);
        st.apply_event(&c_t2, t0);
        st.apply_event(&c_pre2, t0);
        st.apply_event(&c_late_stop1, t0);
        assert_eq!(st.codex.display_state(t0), AgentDisplayState::RunningTool);
        assert_eq!(st.codex.ignored_late_stops, 1);
        st.apply_event(&c_stop2, t0);
        assert_eq!(st.codex.display_state(t0), AgentDisplayState::Idle);

        // Antigravity: invocationNum, executionNum, stepIdx kept separate; observable boundary
        let mut ag_pre1 = mk_ev(HookSource::Antigravity, "PreInvocation", "ag-turn");
        ag_pre1.invocation_num = Some(1);
        let mut ag_tool = mk_ev(HookSource::Antigravity, "PreToolUse", "ag-turn");
        ag_tool.step_idx = Some(19);
        ag_tool.call_id = Some("toolu_01".into());
        ag_tool.tool_name = Some("run_command".into());
        let mut ag_post_tool = mk_ev(HookSource::Antigravity, "PostToolUse", "ag-turn");
        ag_post_tool.step_idx = Some(19);
        ag_post_tool.call_id = Some("toolu_01".into());
        ag_post_tool.tool_name = Some("run_command".into());
        let mut ag_post_inv = mk_ev(HookSource::Antigravity, "PostInvocation", "ag-turn");
        ag_post_inv.invocation_num = Some(1);
        let mut ag_stop = mk_ev(HookSource::Antigravity, "Stop", "ag-turn");
        ag_stop.execution_num = Some(0);
        ag_stop.fully_idle = Some(true);
        ag_stop.termination_reason = Some("NO_TOOL_CALL".into());

        st.apply_event(&ag_pre1, t0);
        assert_eq!(st.antigravity.display_state(t0), AgentDisplayState::Thinking);
        st.apply_event(&ag_tool, t0);
        assert_eq!(
            st.antigravity.display_state(t0),
            AgentDisplayState::RunningTool
        );
        st.apply_event(&ag_post_tool, t0);
        st.apply_event(&ag_post_inv, t0);
        assert_eq!(st.antigravity.display_state(t0), AgentDisplayState::StepDone);
        st.apply_event(&ag_stop, t0);
        assert_eq!(st.antigravity.display_state(t0), AgentDisplayState::Idle);
        println!(
            "[PASS] 3. Turn isolation & Stop semantics (Codex late-stop filtered; Antigravity counters separated)"
        );
    }

    // 4. Codex PermissionRequest selective clearing
    {
        let t0 = Instant::now();
        let mut st = MonitorState::default();
        let mut perm = mk_ev(HookSource::Codex, "PermissionRequest", "c-perm");
        perm.turn_id = Some("t1".into());
        perm.tool_name = Some("Bash".into());
        st.apply_event(&perm, t0);
        assert_eq!(
            st.codex.display_state(t0),
            AgentDisplayState::ApprovalRequested
        );

        let mut other = mk_ev(HookSource::Codex, "PreToolUse", "c-perm");
        other.turn_id = Some("t1".into());
        other.call_id = Some("c_other".into());
        other.tool_name = Some("Read".into());
        st.apply_event(&other, t0);
        assert_eq!(
            st.codex.display_state(t0),
            AgentDisplayState::ApprovalRequested
        );

        let mut stop = mk_ev(HookSource::Codex, "Stop", "c-perm");
        stop.turn_id = Some("t1".into());
        st.apply_event(&stop, t0);
        assert_eq!(st.codex.display_state(t0), AgentDisplayState::Idle);
        println!("[PASS] 4. Codex PermissionRequest selective clearing");
    }

    // 5. Real bounded channel (256) overflow + no silent 10s recovery + no residual RunningTool
    {
        let (pipeline, rx) = BoundedEventPipeline::new();
        let t0 = Instant::now();
        let mut st = MonitorState::default();

        // Session A enters RunningTool
        let mut pre_a = mk_ev(HookSource::Codex, "PreToolUse", "sess-overflow-A");
        pre_a.call_id = Some("call-stuck".into());
        pre_a.tool_name = Some("run_command".into());
        assert!(pipeline.submit(pre_a));
        if let Ok(ev) = rx.try_recv() {
            st.apply_event(&ev, t0);
        }
        assert_eq!(st.codex.display_state(t0), AgentDisplayState::RunningTool);

        // Fill all 256 slots + inject overflow events for sess-overflow-A
        for i in 0..QUEUE_CAPACITY {
            let mut noise = mk_ev(HookSource::Codex, "PreToolUse", "sess-noise");
            noise.call_id = Some(format!("noise-{i}"));
            noise.tool_name = Some("read".into());
            assert!(pipeline.submit(noise));
        }
        let mut overflow_ev = mk_ev(HookSource::Codex, "PostToolUse", "sess-overflow-A");
        overflow_ev.call_id = Some("call-stuck".into());
        let accepted = pipeline.submit(overflow_ev);
        assert!(!accepted, "expected sync_channel(256) to overflow");
        assert_eq!(pipeline.dropped_udp_events.load(Ordering::Relaxed), 1);

        // Drain queued events and apply overflow notices
        while let Ok(ev) = rx.try_recv() {
            st.apply_event(&ev, t0);
        }
        for notice in pipeline.drain_overflows() {
            match notice {
                OverflowNotice::Session(src, sid) => st.mark_overflow(src, Some(&sid), t0),
                OverflowNotice::Global(src) => st.mark_overflow(src, None, t0),
            }
        }
        // Finish noise session cleanly so only sess-overflow-A remains degraded
        let stop_noise = mk_ev(HookSource::Codex, "Stop", "sess-noise");
        st.apply_event(&stop_noise, t0);

        assert_eq!(st.codex.display_state(t0), AgentDisplayState::SyncDegraded);
        // After 10s+ and 35s silence, MUST NOT auto-recover or expose residual RunningTool
        let t12 = t0 + Duration::from_secs(12);
        let t35 = t0 + Duration::from_secs(35);
        assert_eq!(st.codex.display_state(t12), AgentDisplayState::SyncDegraded);
        assert_eq!(st.codex.display_state(t35), AgentDisplayState::SyncDegraded);
        assert_eq!(
            st.codex
                .sessions
                .get("sess-overflow-A")
                .map(|s| s.active_tools.len()),
            Some(0)
        );

        // Other session Stop MUST NOT clear sess-overflow-A degradation
        let stop_other = mk_ev(HookSource::Codex, "Stop", "sess-other");
        st.apply_event(&stop_other, t35);
        assert_eq!(st.codex.display_state(t35), AgentDisplayState::SyncDegraded);

        // Only sess-overflow-A's own trusted Stop/SessionStart clears degradation cleanly
        let stop_a = mk_ev(HookSource::Codex, "Stop", "sess-overflow-A");
        st.apply_event(&stop_a, t35);
        assert_eq!(st.codex.display_state(t35), AgentDisplayState::Idle);
        assert_eq!(st.codex.active_tool_count(), 0);
        println!(
            "[PASS] 5. Bounded sync_channel(256) overflow: SyncDegraded persists across 10s+ silence & other-session Stop, no residual RunningTool"
        );
    }

    // 6. Abnormal non-blocking child process tests (<= 120 ms, exit 0, valid JSON stdout)
    {
        let cases: Vec<(&str, HookSource, &str, Vec<u8>, bool)> = vec![
            (
                "daemon_closed_normal_json",
                HookSource::Antigravity,
                "PreToolUse",
                br#"{"conversationId":"conv-1","hookEventName":"PreToolUse","toolCall":{"id":"t1","name":"run_command"}}"#.to_vec(),
                false,
            ),
            (
                "malformed_truncated_json",
                HookSource::Codex,
                "PostToolUse",
                br#"{"session_id":"s1","tool_name":"bas"#.to_vec(),
                false,
            ),
            (
                "oversized_gt_64kb",
                HookSource::Codex,
                "PreToolUse",
                vec![b'x'; 80 * 1024],
                false,
            ),
            (
                "stdin_never_eof",
                HookSource::Antigravity,
                "Stop",
                Vec::new(),
                true,
            ),
        ];

        for (label, src, ev_name, input_bytes, hold_stdin) in cases {
            let t0 = Instant::now();
            let mut cmd = Command::new(&exe);
            cmd.args([
                "hook",
                "--source",
                src.as_str(),
                "--event",
                ev_name,
                "--udp-port",
                "47899",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

            let mut child = cmd.spawn().map_err(|e| format!("spawn {label}: {e}"))?;
            let held_stdin = if hold_stdin {
                // Keep write end open in child wait without closing EOF
                child.stdin.take()
            } else {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(&input_bytes);
                }
                None
            };

            let out = child
                .wait_with_output()
                .map_err(|e| format!("wait {label}: {e}"))?;
            drop(held_stdin);
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let stdout_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let parsed_ok = serde_json::from_str::<serde_json::Value>(&stdout_str).is_ok();
            if !out.status.success() || !parsed_ok || elapsed_ms > 120.0 {
                return Err(format!(
                    "[FAIL] 6.{label}: status={:?}, elapsed_ms={elapsed_ms:.2}, stdout={stdout_str}",
                    out.status.code()
                ));
            }
            println!(
                "[PASS] 6.{label}: exit=0, elapsed={elapsed_ms:.2} ms (<=120 ms), stdout={stdout_str}"
            );
        }
    }

    // 7. Launch latency benchmarks (direct, cmd /c, pwsh -NoProfile)
    {
        let timing_file = std::env::temp_dir().join("aoostar_proto_hook_timing.csv");
        let _ = std::fs::remove_file(&timing_file);
        let payload = br#"{"session_id":"bench-1","hook_event_name":"PreToolUse","tool_use_id":"c1","tool_name":"shell","turn_id":"t1"}"#;

        let exe_str = exe.to_string_lossy().to_string();
        let timing_str = timing_file.to_string_lossy().to_string();

        let modes: Vec<(&str, usize)> = vec![("direct", 30), ("cmd_c", 30), ("pwsh", 15)];
        for (mode, n) in modes {
            let mut wall_ms = Vec::with_capacity(n);
            for _ in 0..n {
                let t0 = Instant::now();
                let mut child = match mode {
                    "direct" => {
                        let mut c = Command::new(&exe);
                        c.args([
                            "hook",
                            "--source",
                            "codex",
                            "--event",
                            "PreToolUse",
                            "--udp-port",
                            "47899",
                            "--timing-log",
                            &timing_str,
                        ]);
                        c
                    }
                    "cmd_c" => {
                        #[cfg(windows)]
                        use std::os::windows::process::CommandExt;
                        let line = format!(
                            "\"{}\" hook --source codex --event PreToolUse --udp-port 47899",
                            exe_str
                        );
                        let mut c = Command::new("cmd.exe");
                        #[cfg(windows)]
                        c.raw_arg(format!("/c \"{}\"", line));
                        #[cfg(not(windows))]
                        c.args(["/c", &line]);
                        c
                    }
                    _ => {
                        let line = format!(
                            "& \"{}\" hook --source codex --event PreToolUse --udp-port 47899",
                            exe_str
                        );
                        let mut c = Command::new("pwsh.exe");
                        c.args(["-NoLogo", "-NoProfile", "-Command", &line]);
                        c
                    }
                };
                child
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                let mut proc_child = match child.spawn() {
                    Ok(p) => p,
                    Err(e) => {
                        println!("[SKIP] 7.{mode}: spawn failed: {e}");
                        break;
                    }
                };
                if let Some(mut stdin) = proc_child.stdin.take() {
                    let _ = stdin.write_all(payload);
                }
                let out = proc_child
                    .wait_with_output()
                    .map_err(|e| format!("wait {mode}: {e}"))?;
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                if out.status.success() {
                    wall_ms.push(ms);
                }
            }
            if !wall_ms.is_empty() {
                wall_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
                println!(
                    "[BENCH] 7.{mode} (n={}): P50={:.2} ms, P95={:.2} ms, Max={:.2} ms",
                    wall_ms.len(),
                    percentile_sorted(&wall_ms, 0.50),
                    percentile_sorted(&wall_ms, 0.95),
                    wall_ms.last().copied().unwrap_or(0.0)
                );
            }
        }

        if let Ok(csv) = std::fs::read_to_string(&timing_file) {
            let mut in_proc_ms: Vec<f64> = csv
                .lines()
                .filter_map(|l| l.split(',').next())
                .filter_map(|s| s.parse::<f64>().ok())
                .map(|us| us / 1000.0)
                .collect();
            in_proc_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
            if !in_proc_ms.is_empty() {
                println!(
                    "[BENCH] 7.in_process_main_to_exit (n={}): P50={:.3} ms, P95={:.3} ms, Max={:.3} ms",
                    in_proc_ms.len(),
                    percentile_sorted(&in_proc_ms, 0.50),
                    percentile_sorted(&in_proc_ms, 0.95),
                    in_proc_ms.last().copied().unwrap_or(0.0)
                );
            }
            let _ = std::fs::remove_file(&timing_file);
        }
    }

    Ok(())
}
