mod agent_state;
mod config;
mod hook_client;
mod hook_contract;
mod power_tray;
mod proto_hook_recv;
mod proto_serial;
mod protocol;
mod quota;
mod renderer;
mod sys_metrics;

use agent_state::{AgentDisplayState, MonitorState};
use config::{
    DEFAULT_UDP_PORT, FULL_FRAME_DEADLINE_MS, QUOTA_AGY_EVENT_COOLDOWN_MS,
    QUOTA_AGY_POLL_INTERVAL_MS, QUOTA_CODEX_EVENT_COOLDOWN_MS, QUOTA_CODEX_POLL_INTERVAL_MS,
    RENDER_DEBOUNCE_MS, STDIN_TIMEOUT_MS, SYS_METRICS_INTERVAL_MS, WRITE_TIMEOUT_MS,
};
use hook_client::{run_hook_client, HookClientConfig};
use hook_contract::{validate_udp_event, HookSource, NormalizedHookEvent, StdoutPolicy, StdoutVariant, MAX_UDP_PACKET_BYTES};
use power_tray::{acquire_single_instance, hide_console_if_standalone, run_power_tray_loop};
use proto_hook_recv::{BoundedEventPipeline, OverflowNotice};
use proto_serial::{CancelMode, HalfFrameStrategy};
use protocol::{
    resolve_port, run_serial_worker, send_frame_blocks_batched, LatestFrameMailbox, SerialControl,
    SerialPort,
};
use quota::{fetch_antigravity_quota, fetch_codex_quota, now_unix_secs, QuotaSnapshot};
use renderer::{
    build_demo_snapshot, pixmap_to_rgb565_le, render_dashboard, render_test_pattern_pixmap,
    save_pixmap_png, FontBank, RenderSnapshot,
};
use std::net::UdpSocket;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use sys_metrics::{SysMetricsSampler, SysMetricsSnapshot};

fn take_arg(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    if *idx + 1 >= args.len() {
        return Err(format!("missing value for {flag}"));
    }
    *idx += 1;
    Ok(args[*idx].clone())
}

fn print_usage() {
    eprintln!(
        "Usage:
  aoostar-screen [run] [--port COMx] [--udp-port 47891] [--duration-secs N] [--keep-console]
  aoostar-screen --version | -V
  aoostar-screen hook --source <codex|antigravity> [--event <name>] [--udp-port 47891]
  aoostar-screen preview --out <path.png> [--demo] [--test-pattern] [--push] [--port COMx]
  aoostar-screen proto-hook-recv [--udp-port 47891] [--log <file>]
  aoostar-screen proto-hook-selftest
  aoostar-screen proto-serial <discover|handshake|test-pattern|bench|half-frame|power-watch> [options]"
    );
}

fn run_daemon(args: &[String]) -> Result<(), String> {
    let mut explicit_port: Option<String> = None;
    let mut udp_port: u16 = DEFAULT_UDP_PORT;
    let mut duration_secs: Option<u64> = None;
    let mut keep_console = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--port" => explicit_port = Some(take_arg(args, &mut i, "--port")?),
            "--udp-port" => {
                udp_port = take_arg(args, &mut i, "--udp-port")?
                    .parse()
                    .map_err(|_| "invalid --udp-port".to_string())?;
            }
            "--duration-secs" => {
                duration_secs = Some(
                    take_arg(args, &mut i, "--duration-secs")?
                        .parse()
                        .map_err(|_| "invalid --duration-secs".to_string())?,
                );
            }
            "--keep-console" => keep_console = true,
            "--help" | "-h" => {
                print_usage();
                return Ok(());
            }
            other => return Err(format!("unknown flag for run: {other}")),
        }
        i += 1;
    }

    if !keep_console && duration_secs.is_none() {
        hide_console_if_standalone();
    }

    let _instance_guard = acquire_single_instance()?;

    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let mailbox = LatestFrameMailbox::new();
    let mailbox = Arc::new(mailbox);
    let control = SerialControl::new(Arc::clone(&mailbox));
    let (pipeline, rx) = BoundedEventPipeline::new();

    let shared_sys = Arc::new(Mutex::new(SysMetricsSampler::new().sample()));
    let sys_dirty = Arc::new(AtomicBool::new(true));
    let shared_quota = Arc::new(Mutex::new(QuotaSnapshot::default()));
    let quota_dirty = Arc::new(AtomicBool::new(false));
    let agy_quota_req = Arc::new(AtomicBool::new(false));
    let codex_quota_req = Arc::new(AtomicBool::new(false));
    let udp_accepted = Arc::new(AtomicU64::new(0));
    let frames_rendered = Arc::new(AtomicU64::new(0));
    let final_states = Arc::new(Mutex::new((
        AgentDisplayState::Unknown,
        AgentDisplayState::Unknown,
    )));

    // T_UDP: Non-blocking bounded try_send receiver
    let udp_shutdown = Arc::clone(&shutdown_flag);
    let udp_pipe = Arc::clone(&pipeline);
    let udp_accepted_cnt = Arc::clone(&udp_accepted);
    let t_udp = std::thread::spawn(move || {
        let Ok(sock) = UdpSocket::bind(("127.0.0.1", udp_port)) else {
            return;
        };
        let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
        let mut buf = [0u8; MAX_UDP_PACKET_BYTES + 256];
        while !udp_shutdown.load(Ordering::Relaxed) {
            match sock.recv_from(&mut buf) {
                Ok((n, _)) => {
                    if n > MAX_UDP_PACKET_BYTES {
                        udp_pipe.rejected_packets.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    match serde_json::from_slice::<NormalizedHookEvent>(&buf[..n]) {
                        Ok(ev) if validate_udp_event(&ev, n) => {
                            udp_accepted_cnt.fetch_add(1, Ordering::Relaxed);
                            udp_pipe.submit(ev);
                        }
                        _ => {
                            udp_pipe.rejected_packets.fetch_add(1, Ordering::Relaxed);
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

    // T_SYS: 1s Win32 CPU + physical memory + local time sampler
    let sys_shutdown = Arc::clone(&shutdown_flag);
    let sys_store = Arc::clone(&shared_sys);
    let sys_dirty_flag = Arc::clone(&sys_dirty);
    let t_sys = std::thread::spawn(move || {
        let mut sampler = SysMetricsSampler::new();
        while !sys_shutdown.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(SYS_METRICS_INTERVAL_MS));
            if sys_shutdown.load(Ordering::Relaxed) {
                break;
            }
            let snap = sampler.sample();
            if let Ok(mut g) = sys_store.lock() {
                *g = snap;
            }
            sys_dirty_flag.store(true, Ordering::Release);
        }
    });

    // T_QUOTA: Low-frequency background quota collector (Codex local JSONL + Antigravity CLI)
    let quota_shutdown = Arc::clone(&shutdown_flag);
    let quota_store = Arc::clone(&shared_quota);
    let quota_dirty_flag = Arc::clone(&quota_dirty);
    let quota_agy_req = Arc::clone(&agy_quota_req);
    let quota_codex_req = Arc::clone(&codex_quota_req);
    let t_quota = std::thread::spawn(move || {
        let mut last_codex_poll: Option<Instant> = None;
        let mut last_agy_poll: Option<Instant> = None;
        let mut current = QuotaSnapshot::default();

        while !quota_shutdown.load(Ordering::Relaxed) {
            let now = Instant::now();
            let mut changed = false;

            let codex_due = match last_codex_poll {
                None => true,
                Some(t) => {
                    t.elapsed() >= Duration::from_millis(QUOTA_CODEX_POLL_INTERVAL_MS)
                        || (quota_codex_req.load(Ordering::Acquire)
                            && t.elapsed() >= Duration::from_millis(QUOTA_CODEX_EVENT_COOLDOWN_MS))
                }
            };
            if codex_due {
                quota_codex_req.store(false, Ordering::Release);
                last_codex_poll = Some(now);
                if let Some(q) = fetch_codex_quota(now_unix_secs()) {
                    if current.codex != q {
                        current.codex = q;
                        changed = true;
                    }
                }
            }

            if changed {
                if let Ok(mut g) = quota_store.lock() {
                    *g = current.clone();
                }
                quota_dirty_flag.store(true, Ordering::Release);
                changed = false;
            }

            if quota_shutdown.load(Ordering::Relaxed) {
                break;
            }

            let agy_due = match last_agy_poll {
                None => true,
                Some(t) => {
                    t.elapsed() >= Duration::from_millis(QUOTA_AGY_POLL_INTERVAL_MS)
                        || (quota_agy_req.load(Ordering::Acquire)
                            && t.elapsed() >= Duration::from_millis(QUOTA_AGY_EVENT_COOLDOWN_MS))
                }
            };
            if agy_due {
                quota_agy_req.store(false, Ordering::Release);
                last_agy_poll = Some(Instant::now());
                match fetch_antigravity_quota(&quota_shutdown) {
                    Ok(q) => {
                        if current.antigravity != q {
                            current.antigravity = q;
                            changed = true;
                        }
                    }
                    Err(_) => {
                        if (current.antigravity.five_hour.is_some()
                            || current.antigravity.weekly.is_some())
                            && !current.antigravity.stale
                        {
                            current.antigravity.stale = true;
                            changed = true;
                        }
                    }
                }
            }

            if changed {
                if let Ok(mut g) = quota_store.lock() {
                    *g = current.clone();
                }
                quota_dirty_flag.store(true, Ordering::Release);
            }

            // Sleep in short slices so shutdown exits promptly
            for _ in 0..5 {
                if quota_shutdown.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    });

    // T_STATE: State machine + 90ms debounce + 960x376 renderer
    let state_shutdown = Arc::clone(&shutdown_flag);
    let state_pipe = Arc::clone(&pipeline);
    let state_sys = Arc::clone(&shared_sys);
    let state_sys_dirty = Arc::clone(&sys_dirty);
    let state_quota = Arc::clone(&shared_quota);
    let state_quota_dirty = Arc::clone(&quota_dirty);
    let state_agy_req = Arc::clone(&agy_quota_req);
    let state_codex_req = Arc::clone(&codex_quota_req);
    let state_ctrl = Arc::clone(&control);
    let state_mailbox = Arc::clone(&mailbox);
    let state_frames = Arc::clone(&frames_rendered);
    let state_final = Arc::clone(&final_states);
    let t_state = std::thread::spawn(move || {
        let fonts = FontBank::load_system();
        let mut mon = MonitorState::default();
        let mut pending_event_since: Option<Instant> = None;
        let mut first_frame = true;

        while !state_shutdown.load(Ordering::Relaxed) {
            let now = Instant::now();
            let mut got_overflow = false;
            for notice in state_pipe.drain_overflows() {
                match notice {
                    OverflowNotice::Session(src, sid) => mon.mark_overflow(src, Some(&sid), now),
                    OverflowNotice::Global(src) => mon.mark_overflow(src, None, now),
                }
                got_overflow = true;
            }
            if got_overflow && pending_event_since.is_none() {
                pending_event_since = Some(now);
            }

            let note_quota_trigger = |ev: &NormalizedHookEvent| match ev.source {
                HookSource::Antigravity => {
                    if ev.event.eq_ignore_ascii_case("Stop") {
                        state_agy_req.store(true, Ordering::Release);
                    }
                }
                HookSource::Codex => {
                    if ev.event.eq_ignore_ascii_case("Stop")
                        || ev.event.eq_ignore_ascii_case("PostToolUse")
                    {
                        state_codex_req.store(true, Ordering::Release);
                    }
                }
            };

            match rx.recv_timeout(Duration::from_millis(35)) {
                Ok(ev) => {
                    note_quota_trigger(&ev);
                    mon.apply_event(&ev, Instant::now());
                    while let Ok(more) = rx.try_recv() {
                        note_quota_trigger(&more);
                        mon.apply_event(&more, Instant::now());
                    }
                    if pending_event_since.is_none() {
                        pending_event_since = Some(Instant::now());
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }

            let sys_changed = state_sys_dirty.swap(false, Ordering::AcqRel);
            let quota_changed = state_quota_dirty.swap(false, Ordering::AcqRel);
            let debounce_ready = pending_event_since
                .map(|t| t.elapsed() >= Duration::from_millis(RENDER_DEBOUNCE_MS))
                .unwrap_or(false);

            if first_frame || sys_changed || quota_changed || debounce_ready {
                first_frame = false;
                pending_event_since = None;
                let now_r = Instant::now();
                let sys_snap: SysMetricsSnapshot = state_sys
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                let quota_snap: QuotaSnapshot = state_quota
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                let render_snap = RenderSnapshot {
                    sys: sys_snap,
                    codex: mon.codex.render_summary(now_r),
                    antigravity: mon.antigravity.render_summary(now_r),
                    quota: quota_snap,
                    serial_connected: state_ctrl.connected.load(Ordering::Acquire),
                };
                if let Ok(mut st) = state_final.lock() {
                    *st = (render_snap.codex.display_state, render_snap.antigravity.display_state);
                }
                let pixmap = render_dashboard(&fonts, &render_snap);
                let frame_565 = pixmap_to_rgb565_le(&pixmap);
                state_mailbox.publish(frame_565);
                state_frames.fetch_add(1, Ordering::Relaxed);
            }
        }
        let now_end = Instant::now();
        if let Ok(mut st) = state_final.lock() {
            *st = (
                mon.codex.render_summary(now_end).display_state,
                mon.antigravity.render_summary(now_end).display_state,
            );
        }
    });

    // T_SER: Persistent serial worker
    let ser_ctrl = Arc::clone(&control);
    let ser_mailbox = Arc::clone(&mailbox);
    let t_ser = std::thread::spawn(move || {
        run_serial_worker(explicit_port, ser_ctrl, ser_mailbox);
    });

    // T_MAIN: Hidden top-level Win32 power & tray message loop
    let loop_res = run_power_tray_loop(control.clone(), shutdown_flag.clone(), duration_secs);

    shutdown_flag.store(true, Ordering::Release);
    control.shutdown();
    let _ = t_ser.join();
    let _ = t_state.join();
    let _ = t_quota.join();
    let _ = t_sys.join();
    let _ = t_udp.join();

    if duration_secs.is_some() {
        let (codex_st, ag_st) = final_states
            .lock()
            .map(|g| *g)
            .unwrap_or((AgentDisplayState::Unknown, AgentDisplayState::Unknown));
        println!(
            "[run-summary] udp_accepted={} udp_rejected={} udp_dropped={} frames_rendered={} codex={} antigravity={}",
            udp_accepted.load(Ordering::Relaxed),
            pipeline.rejected_packets.load(Ordering::Relaxed),
            pipeline.dropped_udp_events.load(Ordering::Relaxed),
            frames_rendered.load(Ordering::Relaxed),
            codex_st.as_str(),
            ag_st.as_str()
        );
    }

    loop_res
}

fn run_preview(args: &[String]) -> Result<(), String> {
    let mut out_path: Option<String> = None;
    let mut test_pattern = false;
    let mut push = false;
    let mut port_arg: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => out_path = Some(take_arg(args, &mut i, "--out")?),
            "--demo" => test_pattern = false,
            "--test-pattern" => test_pattern = true,
            "--push" => push = true,
            "--port" => port_arg = Some(take_arg(args, &mut i, "--port")?),
            other => return Err(format!("unknown flag for preview: {other}")),
        }
        i += 1;
    }

    let path = out_path.ok_or_else(|| "preview requires --out <path.png>".to_string())?;
    let pixmap = if test_pattern {
        render_test_pattern_pixmap()
    } else {
        let fonts = FontBank::load_system();
        let snap = build_demo_snapshot();
        render_dashboard(&fonts, &snap)
    };
    save_pixmap_png(&pixmap, Path::new(&path))?;
    println!("preview written: {path} ({}x{})", pixmap.width(), pixmap.height());

    if push {
        let port_name = resolve_port(port_arg.as_deref())?;
        let port = SerialPort::open_with_log(&port_name, false, WRITE_TIMEOUT_MS, true, false)?;
        let (resp, hs_ms) = port.handshake()?;
        if !resp.contains(&b'A') {
            return Err(format!("handshake on {port_name} missing 'A'"));
        }
        let frame_565 = pixmap_to_rgb565_le(&pixmap);
        let blocks = send_frame_blocks_batched(
            &port,
            &frame_565,
            None,
            None,
            None,
            Some(Duration::from_millis(FULL_FRAME_DEADLINE_MS)),
            1,
            false,
        )
        .map_err(|e| format!("preview push failed: {e}"))?;
        println!("preview pushed to {port_name}: handshake={hs_ms:.2}ms blocks={blocks}");
    }

    Ok(())
}

fn run_main() -> Result<(), String> {
    let start_instant = Instant::now();
    let args: Vec<String> = std::env::args().collect();

    if args.len() < 2 {
        return run_daemon(&[]);
    }

    if args[1] == "run" {
        return run_daemon(&args[2..]);
    }

    match args[1].as_str() {
        "--version" | "-V" => {
            println!("aoostar-screen {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "preview" => run_preview(&args[2..]),
        "hook" => {
            let mut source: Option<HookSource> = None;
            let mut event = "Unknown".to_string();
            let mut udp_port = DEFAULT_UDP_PORT;
            let mut policy = StdoutPolicy::default();
            let mut dump_redacted_path: Option<String> = None;
            let mut timing_log_path: Option<String> = None;
            let mut stdin_timeout_ms = STDIN_TIMEOUT_MS;

            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--source" => {
                        let v = take_arg(&args, &mut i, "--source")?;
                        source = HookSource::from_str(&v);
                    }
                    "--event" => event = take_arg(&args, &mut i, "--event")?,
                    "--udp-port" => {
                        udp_port = take_arg(&args, &mut i, "--udp-port")?
                            .parse()
                            .map_err(|_| "invalid --udp-port".to_string())?;
                    }
                    "--pre-tool-stdout" => {
                        let v = take_arg(&args, &mut i, "--pre-tool-stdout")?;
                        policy.ag_pre_tool = StdoutVariant::from_str(&v)
                            .ok_or_else(|| "invalid --pre-tool-stdout".to_string())?;
                    }
                    "--stop-stdout" => {
                        let v = take_arg(&args, &mut i, "--stop-stdout")?;
                        policy.ag_stop = StdoutVariant::from_str(&v)
                            .ok_or_else(|| "invalid --stop-stdout".to_string())?;
                    }
                    "--dump-redacted" => {
                        dump_redacted_path = Some(take_arg(&args, &mut i, "--dump-redacted")?);
                    }
                    "--timing-log" => {
                        timing_log_path = Some(take_arg(&args, &mut i, "--timing-log")?);
                    }
                    "--stdin-timeout-ms" => {
                        stdin_timeout_ms = take_arg(&args, &mut i, "--stdin-timeout-ms")?
                            .parse()
                            .map_err(|_| "invalid --stdin-timeout-ms".to_string())?;
                    }
                    other => return Err(format!("unknown flag: {other}")),
                }
                i += 1;
            }

            let src = source.ok_or_else(|| "missing --source".to_string())?;
            run_hook_client(
                HookClientConfig {
                    source: src,
                    event,
                    udp_port,
                    policy,
                    dump_redacted_path,
                    timing_log_path,
                    stdin_timeout_ms,
                },
                start_instant,
            );
        }
        "proto-hook-recv" => {
            let mut udp_port = DEFAULT_UDP_PORT;
            let mut log_path: Option<String> = None;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--udp-port" => {
                        udp_port = take_arg(&args, &mut i, "--udp-port")?
                            .parse()
                            .map_err(|_| "invalid --udp-port".to_string())?;
                    }
                    "--log" => log_path = Some(take_arg(&args, &mut i, "--log")?),
                    other => return Err(format!("unknown flag: {other}")),
                }
                i += 1;
            }
            proto_hook_recv::run_udp_receiver(udp_port, log_path)
        }
        "proto-hook-selftest" => proto_hook_recv::run_selftest(),
        "proto-serial" => {
            if args.len() < 3 {
                print_usage();
                return Err("missing proto-serial subcommand".to_string());
            }
            let sub = args[2].as_str();
            let mut port: Option<String> = None;
            let mut overlapped = false;
            let mut write_timeout_ms = 150u32;
            let mut dtr_rts = true;
            let mut save_bmp: Option<String> = None;
            let mut strategy = HalfFrameStrategy::EndThenOff;
            let mut cancel_mode = CancelMode::None;
            let mut interrupt_pct = 40usize;
            let mut off_hold_ms = 2500u64;
            let mut batch_packets = 1usize;
            let mut deadline_secs = 120u64;
            let mut full_iters = 3usize;

            let mut i = 3;
            while i < args.len() {
                match args[i].as_str() {
                    "--port" => port = Some(take_arg(&args, &mut i, "--port")?),
                    "--overlapped" => overlapped = true,
                    "--write-timeout-ms" => {
                        write_timeout_ms = take_arg(&args, &mut i, "--write-timeout-ms")?
                            .parse()
                            .map_err(|_| "invalid --write-timeout-ms".to_string())?;
                    }
                    "--no-dtr-rts" => dtr_rts = false,
                    "--save-bmp" => save_bmp = Some(take_arg(&args, &mut i, "--save-bmp")?),
                    "--strategy" => {
                        let v = take_arg(&args, &mut i, "--strategy")?;
                        strategy = HalfFrameStrategy::from_str(&v)
                            .ok_or_else(|| "invalid --strategy".to_string())?;
                    }
                    "--cancel-mode" => {
                        let v = take_arg(&args, &mut i, "--cancel-mode")?;
                        cancel_mode = CancelMode::from_str(&v)
                            .ok_or_else(|| "invalid --cancel-mode".to_string())?;
                    }
                    "--interrupt-pct" => {
                        interrupt_pct = take_arg(&args, &mut i, "--interrupt-pct")?
                            .parse()
                            .map_err(|_| "invalid --interrupt-pct".to_string())?;
                    }
                    "--off-hold-ms" => {
                        off_hold_ms = take_arg(&args, &mut i, "--off-hold-ms")?
                            .parse()
                            .map_err(|_| "invalid --off-hold-ms".to_string())?;
                    }
                    "--batch-packets" => {
                        batch_packets = take_arg(&args, &mut i, "--batch-packets")?
                            .parse()
                            .map_err(|_| "invalid --batch-packets".to_string())?;
                    }
                    "--deadline-secs" => {
                        deadline_secs = take_arg(&args, &mut i, "--deadline-secs")?
                            .parse()
                            .map_err(|_| "invalid --deadline-secs".to_string())?;
                    }
                    "--full-iters" => {
                        full_iters = take_arg(&args, &mut i, "--full-iters")?
                            .parse()
                            .map_err(|_| "invalid --full-iters".to_string())?;
                    }
                    other => return Err(format!("unknown flag: {other}")),
                }
                i += 1;
            }

            match sub {
                "discover" => proto_serial::cmd_discover(),
                "handshake" => {
                    proto_serial::cmd_handshake(port.as_deref(), overlapped, write_timeout_ms, dtr_rts)
                }
                "test-pattern" => proto_serial::cmd_test_pattern(
                    port.as_deref(),
                    save_bmp.as_deref(),
                    write_timeout_ms,
                    overlapped,
                    dtr_rts,
                    batch_packets,
                    deadline_secs,
                ),
                "bench" => proto_serial::cmd_bench(
                    port.as_deref(),
                    write_timeout_ms,
                    overlapped,
                    dtr_rts,
                    batch_packets,
                    full_iters,
                ),
                "half-frame" => proto_serial::cmd_half_frame(
                    port.as_deref(),
                    strategy,
                    cancel_mode,
                    interrupt_pct,
                    off_hold_ms,
                    write_timeout_ms,
                    dtr_rts,
                    batch_packets,
                ),
                "power-watch" => proto_serial::cmd_power_watch(
                    port.as_deref(),
                    strategy,
                    cancel_mode,
                    write_timeout_ms,
                    dtr_rts,
                    batch_packets,
                ),
                other => Err(format!("unknown proto-serial subcommand: {other}")),
            }
        }
        other => {
            print_usage();
            Err(format!("unknown subcommand: {other}"))
        }
    }
}

fn main() {
    if let Err(e) = run_main() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
