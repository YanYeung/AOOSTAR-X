use crate::config::STDIN_MAX_BYTES;
use crate::hook_contract::{
    parse_hook_payload, safe_stdout_for, HookSource, StdoutPolicy, MAX_SENDER_UDP_BYTES,
};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::UdpSocket;
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub struct HookClientConfig {
    pub source: HookSource,
    pub event: String,
    pub udp_port: u16,
    pub policy: StdoutPolicy,
    pub dump_redacted_path: Option<String>,
    pub timing_log_path: Option<String>,
    pub stdin_timeout_ms: u64,
}

pub fn run_hook_client(cfg: HookClientConfig, start_instant: Instant) -> ! {
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = Vec::with_capacity(4096);
        let stdin = std::io::stdin();
        let mut limited = stdin.lock().take(STDIN_MAX_BYTES as u64);
        let _ = limited.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });

    let timeout = Duration::from_millis(cfg.stdin_timeout_ms);
    let (raw, timed_out) = match rx.recv_timeout(timeout) {
        Ok(data) => (data, false),
        Err(_) => (Vec::new(), true),
    };

    let env_ag_conv_id = std::env::var("ANTIGRAVITY_CONVERSATION_ID").ok();
    let parsed = parse_hook_payload(
        cfg.source,
        &cfg.event,
        &raw,
        env_ag_conv_id.as_deref(),
        timed_out,
    );

    let effective_event_name: String = parsed
        .event
        .as_ref()
        .map(|e| e.event.clone())
        .unwrap_or_else(|| cfg.event.clone());

    if let Some(mut ev) = parsed.event {
        let mut payload = serde_json::to_vec(&ev).unwrap_or_default();
        if payload.len() > MAX_SENDER_UDP_BYTES {
            ev.termination_reason = None;
            ev.project = None;
            payload = serde_json::to_vec(&ev).unwrap_or_default();
        }
        if !payload.is_empty() && payload.len() <= MAX_SENDER_UDP_BYTES {
            if let Ok(sock) = UdpSocket::bind("127.0.0.1:0") {
                let _ = sock.send_to(&payload, ("127.0.0.1", cfg.udp_port));
            }
        }
    }

    let resolved_debug_path = cfg.dump_redacted_path.clone().or_else(|| {
        if std::env::var("AOOSTAR_HOOK_DEBUG").ok().as_deref() == Some("1") {
            match std::env::var("AOOSTAR_HOOK_DEBUG_LOG") {
                Ok(p) if !p.trim().is_empty() => Some(p),
                _ => Some(
                    std::env::temp_dir()
                        .join("aoostar-hook-debug.jsonl")
                        .to_string_lossy()
                        .into_owned(),
                ),
            }
        } else {
            None
        }
    });

    if let Some(path) = resolved_debug_path.as_deref() {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{}", parsed.redacted_json);
        }
    }

    let stdout_json = safe_stdout_for(cfg.source, &effective_event_name, cfg.policy);
    {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        let _ = out.write_all(stdout_json.as_bytes());
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }

    let resolved_timing_path = cfg.timing_log_path.clone().or_else(|| {
        std::env::var("AOOSTAR_HOOK_TIMING_LOG")
            .ok()
            .filter(|p| !p.trim().is_empty())
    });

    if let Some(path) = resolved_timing_path.as_deref() {
        let elapsed_us = start_instant.elapsed().as_micros();
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(
                f,
                "{},{},{},{}",
                elapsed_us,
                parsed.status.as_str(),
                cfg.source.as_str(),
                effective_event_name
            );
        }
    }

    std::process::exit(0);
}
