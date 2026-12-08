use crate::config::{BLOCK_BYTES, NUM_BLOCKS, SCREEN_HEIGHT, SCREEN_WIDTH};
use crate::protocol::{
    build_test_pattern_rgb, discover_aoostar_ports, resolve_port, rgb_to_rgb565_le_frame,
    send_frame_blocks_batched, SerialPort, WriteErr, CMD_OFF, FRAME_END,
};
use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, GetLastError, DUPLICATE_SAME_ACCESS, HANDLE, LPARAM, LRESULT,
    WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread};
use windows_sys::Win32::System::IO::{CancelIoEx, CancelSynchronousIo};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, PostQuitMessage,
    RegisterClassW, TranslateMessage, CW_USEDEFAULT, MSG, PBT_APMRESUMEAUTOMATIC,
    PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, WM_DESTROY, WM_POWERBROADCAST, WNDCLASSW,
    WS_OVERLAPPEDWINDOW,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HalfFrameStrategy {
    DirectOff,
    EndThenOff,
}

impl HalfFrameStrategy {
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "direct-off" | "1" => Some(Self::DirectOff),
            "end-then-off" | "2" => Some(Self::EndThenOff),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::DirectOff => "direct-off",
            Self::EndThenOff => "end-then-off",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelMode {
    None,
    SyncCancel,
    OverlappedCancel,
}

impl CancelMode {
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "sync-cancel" => Some(Self::SyncCancel),
            "overlapped-cancel" => Some(Self::OverlappedCancel),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::SyncCancel => "sync-cancel",
            Self::OverlappedCancel => "overlapped-cancel",
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn build_solid_rgb(r: u8, g: u8, b: u8) -> Vec<u8> {
    let mut rgb = vec![0u8; SCREEN_WIDTH * SCREEN_HEIGHT * 3];
    for px in rgb.chunks_exact_mut(3) {
        px[0] = r;
        px[1] = g;
        px[2] = b;
    }
    rgb
}

fn save_rgb24_bmp(path: &str, rgb: &[u8]) -> Result<(), String> {
    let row_bytes = SCREEN_WIDTH * 3;
    let file_size = 54 + row_bytes * SCREEN_HEIGHT;
    let mut f = File::create(path).map_err(|e| format!("create bmp: {e}"))?;
    let mut hdr = [0u8; 54];
    hdr[0] = b'B';
    hdr[1] = b'M';
    hdr[2..6].copy_from_slice(&(file_size as u32).to_le_bytes());
    hdr[10..14].copy_from_slice(&54u32.to_le_bytes());
    hdr[14..18].copy_from_slice(&40u32.to_le_bytes());
    hdr[18..22].copy_from_slice(&(SCREEN_WIDTH as i32).to_le_bytes());
    hdr[22..26].copy_from_slice(&(-(SCREEN_HEIGHT as i32)).to_le_bytes());
    hdr[26..28].copy_from_slice(&1u16.to_le_bytes());
    hdr[28..30].copy_from_slice(&24u16.to_le_bytes());
    f.write_all(&hdr).map_err(|e| format!("write hdr: {e}"))?;
    let mut bgr = vec![0u8; rgb.len()];
    for (i, px) in rgb.chunks_exact(3).enumerate() {
        bgr[i * 3] = px[2];
        bgr[i * 3 + 1] = px[1];
        bgr[i * 3 + 2] = px[0];
    }
    f.write_all(&bgr).map_err(|e| format!("write pixels: {e}"))?;
    Ok(())
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn fmt_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn cmd_discover() -> Result<(), String> {
    let ports = discover_aoostar_ports();
    println!("discovered_vid_0416_pid_90a1_ports={:?}", ports);
    if ports.is_empty() {
        return Err("no matching serial port found".to_string());
    }
    Ok(())
}

pub fn cmd_handshake(
    port_arg: Option<&str>,
    overlapped: bool,
    write_timeout_ms: u32,
    dtr_rts: bool,
) -> Result<(), String> {
    let port_name = resolve_port(port_arg)?;
    let port = SerialPort::open_with_log(&port_name, overlapped, write_timeout_ms, dtr_rts, true)?;
    let (resp, ms) = port.handshake()?;
    let has_a = resp.contains(&b'A');
    println!(
        "port={port_name} overlapped={overlapped} dtr_rts={dtr_rts} handshake_ms={ms:.2} resp_len={} contains_A={has_a} resp_hex=[{}]",
        resp.len(),
        fmt_hex(&resp)
    );
    if !has_a {
        return Err("handshake response did not contain 0x41 ('A')".to_string());
    }
    Ok(())
}

pub fn cmd_test_pattern(
    port_arg: Option<&str>,
    save_bmp: Option<&str>,
    write_timeout_ms: u32,
    overlapped: bool,
    dtr_rts: bool,
    batch_packets: usize,
    deadline_secs: u64,
) -> Result<(), String> {
    let rgb = build_test_pattern_rgb();
    if let Some(bmp_path) = save_bmp {
        save_rgb24_bmp(bmp_path, &rgb)?;
        println!("saved_reference_bmp={bmp_path}");
    }
    let frame = rgb_to_rgb565_le_frame(&rgb);
    let port_name = resolve_port(port_arg)?;
    let port = SerialPort::open_with_log(&port_name, overlapped, write_timeout_ms, dtr_rts, true)?;
    let (resp, hs_ms) = port.handshake()?;
    println!(
        "handshake port={port_name} ms={hs_ms:.2} contains_A={} hex=[{}]",
        resp.contains(&b'A'),
        fmt_hex(&resp)
    );
    let t0 = Instant::now();
    let dl = if deadline_secs == 0 {
        None
    } else {
        Some(Duration::from_secs(deadline_secs))
    };
    let blocks =
        send_frame_blocks_batched(&port, &frame, None, None, None, dl, batch_packets, true)
            .map_err(|e| format!("send_frame_blocks failed: {e}"))?;
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let total_wire_bytes = 16 + blocks * 59 + 8;
    let kbps = (total_wire_bytes as f64 / 1024.0) / (ms / 1000.0);
    println!("test_pattern_sent blocks={blocks} batch={batch_packets} wire_bytes={total_wire_bytes} elapsed_ms={ms:.2} throughput_kbps={kbps:.2}");
    Ok(())
}

pub fn cmd_bench(
    port_arg: Option<&str>,
    write_timeout_ms: u32,
    overlapped: bool,
    dtr_rts: bool,
    batch_packets: usize,
    full_iters: usize,
) -> Result<(), String> {
    let port_name = resolve_port(port_arg)?;
    let port = SerialPort::open_with_log(&port_name, overlapped, write_timeout_ms, dtr_rts, true)?;
    let (resp, _) = port.handshake()?;
    if !resp.contains(&b'A') {
        return Err(format!("handshake missing 'A': [{}]", fmt_hex(&resp)));
    }

    let pattern = rgb_to_rgb565_le_frame(&build_test_pattern_rgb());
    let mut full_times = Vec::new();
    for i in 0..full_iters.max(1) {
        let mut alt = pattern.clone();
        if i % 2 == 1 {
            for b in alt.iter_mut() {
                *b ^= 0x01;
            }
        }
        let t0 = Instant::now();
        match send_frame_blocks_batched(
            &port,
            &alt,
            None,
            None,
            None,
            Some(Duration::from_secs(60)),
            batch_packets,
            true,
        ) {
            Ok(blocks) => {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                println!("  full#{i}: blocks={blocks} batch={batch_packets} ms={ms:.2} timeout=false");
                full_times.push(ms);
            }
            Err(WriteErr::TimeoutOrAborted(c)) => {
                return Err(format!("full frame #{i} timed out (win32={c})"));
            }
            Err(e) => return Err(format!("full frame #{i} failed: {e}")),
        }
    }

    let mut base = pattern.clone();
    send_frame_blocks_batched(
        &port,
        &base,
        None,
        None,
        None,
        Some(Duration::from_secs(60)),
        batch_packets,
        false,
    )
    .map_err(|e| format!("baseline sync failed: {e}"))?;

    let mut pct5_times = Vec::new();
    for i in 0..15 {
        let mut next = base.clone();
        let count = (NUM_BLOCKS as f64 * 0.05).round() as usize;
        for b_idx in 0..count {
            let idx = (b_idx * 19 + i * 7) % NUM_BLOCKS;
            next[idx * BLOCK_BYTES] ^= 0xFF;
        }
        let t0 = Instant::now();
        match send_frame_blocks_batched(
            &port,
            &next,
            Some(&base),
            None,
            None,
            Some(Duration::from_secs(20)),
            batch_packets,
            false,
        ) {
            Ok(blocks) => {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                pct5_times.push(ms);
                base = next;
                if i == 0 {
                    println!("  diff5% sample blocks={blocks} batch={batch_packets} ms={ms:.2}");
                }
            }
            Err(WriteErr::TimeoutOrAborted(c)) => {
                return Err(format!("diff 5% #{i} timed out (win32={c})"));
            }
            Err(e) => return Err(format!("diff 5% #{i} failed: {e}")),
        }
    }

    let mut pct20_times = Vec::new();
    for i in 0..10 {
        let mut next = base.clone();
        let count = (NUM_BLOCKS as f64 * 0.20).round() as usize;
        for b_idx in 0..count {
            let idx = (b_idx * 5 + i * 11) % NUM_BLOCKS;
            next[idx * BLOCK_BYTES] ^= 0xAA;
        }
        let t0 = Instant::now();
        match send_frame_blocks_batched(
            &port,
            &next,
            Some(&base),
            None,
            None,
            Some(Duration::from_secs(30)),
            batch_packets,
            false,
        ) {
            Ok(blocks) => {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                pct20_times.push(ms);
                base = next;
                if i == 0 {
                    println!("  diff20% sample blocks={blocks} batch={batch_packets} ms={ms:.2}");
                }
            }
            Err(WriteErr::TimeoutOrAborted(c)) => {
                return Err(format!("diff 20% #{i} timed out (win32={c})"));
            }
            Err(e) => return Err(format!("diff 20% #{i} failed: {e}")),
        }
    }

    let _ = send_frame_blocks_batched(
        &port,
        &pattern,
        Some(&base),
        None,
        None,
        Some(Duration::from_secs(60)),
        batch_packets,
        false,
    );

    for (label, mut v, blocks_est) in [
        ("full_100pct", full_times, NUM_BLOCKS),
        ("diff_5pct", pct5_times, 768),
        ("diff_20pct", pct20_times, 3072),
    ] {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p50 = percentile(&v, 0.50);
        let p99 = percentile(&v, 0.99);
        let wire_kb = (16 + blocks_est * 59 + 8) as f64 / 1024.0;
        let kbps = wire_kb / (p50 / 1000.0);
        println!(
            "BENCH[{label}] batch={batch_packets} write_timeout_ms={write_timeout_ms} overlapped={overlapped} timeouts=0 n={} min={:.2}ms p50={:.2}ms p99={:.2}ms max={:.2}ms p50_throughput={:.2}KB/s",
            v.len(),
            v.first().copied().unwrap_or(0.0),
            p50,
            p99,
            v.last().copied().unwrap_or(0.0),
            kbps
        );
    }

    Ok(())
}

pub fn cmd_half_frame(
    port_arg: Option<&str>,
    strategy: HalfFrameStrategy,
    cancel_mode: CancelMode,
    interrupt_pct: usize,
    off_hold_ms: u64,
    write_timeout_ms: u32,
    dtr_rts: bool,
    batch_packets: usize,
) -> Result<(), String> {
    let overlapped = cancel_mode == CancelMode::OverlappedCancel;
    let port_name = resolve_port(port_arg)?;
    let port =
        SerialPort::open_with_log(&port_name, overlapped, write_timeout_ms, dtr_rts, true)?;
    let port_raw = port.raw_handle_usize();
    let (resp, _) = port.handshake()?;
    if !resp.contains(&b'A') {
        return Err(format!("initial handshake missing 'A': [{}]", fmt_hex(&resp)));
    }

    let red_frame = rgb_to_rgb565_le_frame(&build_solid_rgb(220, 20, 20));
    let blue_frame = rgb_to_rgb565_le_frame(&build_solid_rgb(20, 60, 220));
    let recovery_frame = rgb_to_rgb565_le_frame(&build_test_pattern_rgb());

    let t_base = Instant::now();
    send_frame_blocks_batched(
        &port,
        &red_frame,
        None,
        None,
        None,
        Some(Duration::from_secs(60)),
        batch_packets,
        false,
    )
    .map_err(|e| format!("initial red baseline failed: {e}"))?;
    println!(
        "half_frame: baseline red frame sent in {:.2} ms (batch={batch_packets})",
        t_base.elapsed().as_secs_f64() * 1000.0
    );

    let preempt = Arc::new(AtomicBool::new(false));
    let worker_done = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(AtomicUsize::new(0));
    let target_blocks = (NUM_BLOCKS * interrupt_pct.clamp(10, 90)) / 100;

    let (tx_tid, rx_tid) = std::sync::mpsc::channel::<usize>();
    let preempt_worker = Arc::clone(&preempt);
    let worker_done_flag = Arc::clone(&worker_done);
    let prog_worker = Arc::clone(&progress);
    let trigger_time_slot: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let trigger_slot_ctrl = Arc::clone(&trigger_time_slot);

    let worker = std::thread::spawn(move || -> Result<(usize, f64, usize, bool, f64), String> {
        let mut real_thread_handle: HANDLE = std::ptr::null_mut();
        unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                GetCurrentThread(),
                GetCurrentProcess(),
                &mut real_thread_handle,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            );
        }
        let _ = tx_tid.send(real_thread_handle as usize);

        let send_res = send_frame_blocks_batched(
            &port,
            &blue_frame,
            Some(&red_frame),
            Some(&preempt_worker),
            Some(&prog_worker),
            Some(Duration::from_secs(60)),
            batch_packets,
            false,
        );
        let sent_before_abort = prog_worker.load(Ordering::Acquire);
        let t_abort_caught = Instant::now();
        if send_res.is_ok() {
            worker_done_flag.store(true, Ordering::Release);
            unsafe { CloseHandle(real_thread_handle) };
            return Err("frame finished before interrupt triggered".to_string());
        }
        if !preempt_worker.load(Ordering::Acquire) {
            worker_done_flag.store(true, Ordering::Release);
            unsafe { CloseHandle(real_thread_handle) };
            return Err(format!("send aborted before preempt: {:?}", send_res.err()));
        }

        if strategy == HalfFrameStrategy::EndThenOff {
            port.write_all_packet(&FRAME_END)
                .map_err(|e| format!("strategy end-then-off FRAME_END failed: {e}"))?;
        }
        port.write_all_packet(&CMD_OFF)
            .map_err(|e| format!("CMD_OFF write failed: {e}"))?;

        let trigger_instant = trigger_time_slot
            .lock()
            .ok()
            .and_then(|g| *g)
            .unwrap_or(t_abort_caught);
        let off_ms = trigger_instant.elapsed().as_secs_f64() * 1000.0;

        unsafe { CloseHandle(real_thread_handle) };

        std::thread::sleep(Duration::from_millis(off_hold_ms));

        let (resp_on, _hs_ms) = port.handshake()?;
        let has_a = resp_on.contains(&b'A');
        let t_rec = Instant::now();
        let rec_blocks = send_frame_blocks_batched(
            &port,
            &recovery_frame,
            None,
            None,
            None,
            Some(Duration::from_secs(60)),
            batch_packets,
            false,
        )
        .map_err(|e| format!("recovery full frame failed: {e}"))?;
        let rec_ms = t_rec.elapsed().as_secs_f64() * 1000.0;

        Ok((sent_before_abort, off_ms, rec_blocks, has_a, rec_ms))
    });

    let thread_handle_usize = rx_tid
        .recv()
        .map_err(|_| "worker failed to report thread handle".to_string())?;

    while progress.load(Ordering::Acquire) < target_blocks
        && !worker_done.load(Ordering::Acquire)
    {
        std::thread::sleep(Duration::from_millis(5));
    }

    if !worker_done.load(Ordering::Acquire) {
        let t_trig = Instant::now();
        if let Ok(mut g) = trigger_slot_ctrl.lock() {
            *g = Some(t_trig);
        }
        preempt.store(true, Ordering::Release);
        match cancel_mode {
            CancelMode::None => {}
            CancelMode::SyncCancel => {
                let ok = unsafe { CancelSynchronousIo(thread_handle_usize as HANDLE) };
                let err = if ok == 0 { unsafe { GetLastError() } } else { 0 };
                println!("CancelSynchronousIo called: ok={ok} last_err={err}");
            }
            CancelMode::OverlappedCancel => {
                let ok = unsafe { CancelIoEx(port_raw as HANDLE, std::ptr::null()) };
                let err = if ok == 0 { unsafe { GetLastError() } } else { 0 };
                println!("CancelIoEx called: ok={ok} last_err={err}");
            }
        }
    }

    let (sent_blocks, off_ms, rec_blocks, reopen_has_a, rec_ms) =
        worker.join().map_err(|_| "worker panicked".to_string())??;

    println!(
        "HALF_FRAME strategy={} cancel_mode={} write_timeout_ms={} interrupted_at={}/{} ({:.1}%) trigger_to_cmd_off_ms={:.2} reopen_contains_A={} recovery_blocks={} recovery_ms={:.2}",
        strategy.as_str(),
        cancel_mode.as_str(),
        write_timeout_ms,
        sent_blocks,
        NUM_BLOCKS,
        (sent_blocks as f64 * 100.0) / NUM_BLOCKS as f64,
        off_ms,
        reopen_has_a,
        rec_blocks,
        rec_ms
    );
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PowerPhase {
    Active,
    Suspended,
    Resuming,
}

struct WatchShared {
    phase: PowerPhase,
    preempt: AtomicBool,
    serial_thread_handle: usize,
    port_handle: usize,
    suspend_triggered_at: Option<Instant>,
    quit: bool,
}

static WATCH_SHARED: Mutex<Option<Arc<(Mutex<WatchShared>, Condvar)>>> = Mutex::new(None);
static WATCH_CANCEL_MODE: Mutex<CancelMode> = Mutex::new(CancelMode::None);

unsafe extern "system" fn power_wnd_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_POWERBROADCAST {
        let wp = wparam as u32;
        if let Ok(guard) = WATCH_SHARED.lock() {
            if let Some(shared_arc) = guard.as_ref() {
                let (lock, cvar) = &**shared_arc;
                if let Ok(mut st) = lock.lock() {
                    if wp == PBT_APMSUSPEND {
                        println!("[power-watch] WM_POWERBROADCAST: PBT_APMSUSPEND");
                        st.phase = PowerPhase::Suspended;
                        st.suspend_triggered_at = Some(Instant::now());
                        st.preempt.store(true, Ordering::Release);
                        let cmode = *WATCH_CANCEL_MODE.lock().unwrap();
                        match cmode {
                            CancelMode::None => {}
                            CancelMode::SyncCancel => {
                                if st.serial_thread_handle != 0 {
                                    let _ = CancelSynchronousIo(st.serial_thread_handle as HANDLE);
                                }
                            }
                            CancelMode::OverlappedCancel => {
                                if st.port_handle != 0 {
                                    let _ = CancelIoEx(st.port_handle as HANDLE, std::ptr::null());
                                }
                            }
                        }
                        cvar.notify_all();
                    } else if wp == PBT_APMRESUMEAUTOMATIC || wp == PBT_APMRESUMESUSPEND {
                        let ev_name = if wp == PBT_APMRESUMEAUTOMATIC {
                            "PBT_APMRESUMEAUTOMATIC"
                        } else {
                            "PBT_APMRESUMESUSPEND"
                        };
                        if st.phase == PowerPhase::Suspended {
                            println!(
                                "[power-watch] WM_POWERBROADCAST: {ev_name} -> transitioning Suspended -> Resuming"
                            );
                            st.phase = PowerPhase::Resuming;
                            cvar.notify_all();
                        } else {
                            println!(
                                "[power-watch] WM_POWERBROADCAST: {ev_name} deduplicated (phase={:?})",
                                st.phase
                            );
                        }
                    }
                }
            }
        }
        return 1;
    }
    if msg == WM_DESTROY {
        PostQuitMessage(0);
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub fn cmd_power_watch(
    port_arg: Option<&str>,
    strategy: HalfFrameStrategy,
    cancel_mode: CancelMode,
    write_timeout_ms: u32,
    dtr_rts: bool,
    batch_packets: usize,
) -> Result<(), String> {
    let overlapped = cancel_mode == CancelMode::OverlappedCancel;
    let explicit_port = port_arg.map(|s| s.to_string());
    *WATCH_CANCEL_MODE.lock().unwrap() = cancel_mode;

    let shared = Arc::new((
        Mutex::new(WatchShared {
            phase: PowerPhase::Active,
            preempt: AtomicBool::new(false),
            serial_thread_handle: 0,
            port_handle: 0,
            suspend_triggered_at: None,
            quit: false,
        }),
        Condvar::new(),
    ));
    *WATCH_SHARED.lock().unwrap() = Some(Arc::clone(&shared));

    let shared_worker = Arc::clone(&shared);
    std::thread::spawn(move || {
        let mut real_thread_handle: HANDLE = std::ptr::null_mut();
        unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                GetCurrentThread(),
                GetCurrentProcess(),
                &mut real_thread_handle,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            );
        }
        {
            let (lock, _) = &*shared_worker;
            if let Ok(mut st) = lock.lock() {
                st.serial_thread_handle = real_thread_handle as usize;
            }
        }

        let pat_a = rgb_to_rgb565_le_frame(&build_test_pattern_rgb());
        let pat_b = rgb_to_rgb565_le_frame(&build_solid_rgb(20, 120, 220));
        let mut toggle = false;
        let backoff_secs = [1u64, 2, 5];
        let mut backoff_idx = 0usize;

        loop {
            let (phase_now, suspend_ts, quit_now) = {
                let (lock, _) = &*shared_worker;
                let st = lock.lock().unwrap();
                (st.phase, st.suspend_triggered_at, st.quit)
            };
            if quit_now {
                break;
            }

            if phase_now == PowerPhase::Suspended {
                let (lock, cvar) = &*shared_worker;
                let mut st = lock.lock().unwrap();
                while st.phase == PowerPhase::Suspended && !st.quit {
                    st = cvar.wait(st).unwrap();
                }
                continue;
            }

            if phase_now == PowerPhase::Resuming {
                println!("[power-watch] waiting 1800ms for USB CDC re-enumeration...");
                std::thread::sleep(Duration::from_millis(1800));
                let (lock, _) = &*shared_worker;
                let mut st = lock.lock().unwrap();
                if st.phase == PowerPhase::Resuming {
                    st.phase = PowerPhase::Active;
                    st.preempt.store(false, Ordering::Release);
                }
                backoff_idx = 0;
            }

            let port_name = match resolve_port(explicit_port.as_deref()) {
                Ok(p) => p,
                Err(e) => {
                    let wait_s = backoff_secs[backoff_idx.min(backoff_secs.len() - 1)];
                    backoff_idx = (backoff_idx + 1).min(backoff_secs.len() - 1);
                    println!("[power-watch] discover failed ({e}), retry in {wait_s}s");
                    std::thread::sleep(Duration::from_secs(wait_s));
                    continue;
                }
            };

            let port =
                match SerialPort::open_with_log(&port_name, overlapped, write_timeout_ms, dtr_rts, true) {
                    Ok(p) => p,
                    Err(e) => {
                        let wait_s = backoff_secs[backoff_idx.min(backoff_secs.len() - 1)];
                        backoff_idx = (backoff_idx + 1).min(backoff_secs.len() - 1);
                        println!("[power-watch] open {port_name} failed ({e}), retry in {wait_s}s");
                        std::thread::sleep(Duration::from_secs(wait_s));
                        continue;
                    }
                };
            {
                let (lock, _) = &*shared_worker;
                let mut st = lock.lock().unwrap();
                st.port_handle = port.raw_handle_usize();
            }

            match port.handshake() {
                Ok((resp, ms)) => {
                    println!(
                        "[power-watch] connected {port_name} handshake={ms:.2}ms contains_A={}",
                        resp.contains(&b'A')
                    );
                    backoff_idx = 0;
                }
                Err(e) => {
                    println!("[power-watch] handshake failed: {e}");
                    let (lock, _) = &*shared_worker;
                    lock.lock().unwrap().port_handle = 0;
                    drop(port);
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
            }

            loop {
                let (phase_chk, trig_ts, quit_chk) = {
                    let (lock, _) = &*shared_worker;
                    let st = lock.lock().unwrap();
                    (st.phase, st.suspend_triggered_at, st.quit)
                };
                if quit_chk || phase_chk != PowerPhase::Active {
                    break;
                }

                let frame = if toggle { &pat_b } else { &pat_a };
                toggle = !toggle;

                let preempt_flag = {
                    let (lock, _) = &*shared_worker;
                    let st = lock.lock().unwrap();
                    st.preempt.load(Ordering::Acquire)
                };
                if preempt_flag {
                    if let Some(ts) = trig_ts.or(suspend_ts) {
                        if strategy == HalfFrameStrategy::EndThenOff {
                            let _ = port.write_all_packet(&FRAME_END);
                        }
                        let _ = port.write_all_packet(&CMD_OFF);
                        println!(
                            "[power-watch] suspend_to_cmd_off_ms={:.2} strategy={}",
                            ts.elapsed().as_secs_f64() * 1000.0,
                            strategy.as_str()
                        );
                    }
                    break;
                }

                let preempt_ref: &AtomicBool = unsafe {
                    let (lock, _) = &*shared_worker;
                    let guard = lock.lock().unwrap();
                    &*(&guard.preempt as *const AtomicBool)
                };

                match send_frame_blocks_batched(
                    &port,
                    frame,
                    None,
                    Some(preempt_ref),
                    None,
                    Some(Duration::from_secs(60)),
                    batch_packets,
                    false,
                ) {
                    Ok(n) => {
                        println!("[power-watch] full frame ok ({n} blocks)");
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    Err(WriteErr::Preempted) | Err(WriteErr::TimeoutOrAborted(_)) => {
                        let (is_susp, ts_opt) = {
                            let (lock, _) = &*shared_worker;
                            let st = lock.lock().unwrap();
                            (st.phase == PowerPhase::Suspended, st.suspend_triggered_at)
                        };
                        if is_susp {
                            if strategy == HalfFrameStrategy::EndThenOff {
                                let _ = port.write_all_packet(&FRAME_END);
                            }
                            let _ = port.write_all_packet(&CMD_OFF);
                            if let Some(ts) = ts_opt {
                                println!(
                                    "[power-watch] suspend_to_cmd_off_ms={:.2} strategy={} cancel={}",
                                    ts.elapsed().as_secs_f64() * 1000.0,
                                    strategy.as_str(),
                                    cancel_mode.as_str()
                                );
                            }
                            break;
                        } else {
                            println!("[power-watch] write timeout/aborted, reopening...");
                            break;
                        }
                    }
                    Err(WriteErr::Io(code)) => {
                        println!("[power-watch] serial IO error (win32={code}), closing for reconnect...");
                        break;
                    }
                }
            }

            {
                let (lock, _) = &*shared_worker;
                lock.lock().unwrap().port_handle = 0;
            }
            drop(port);
            std::thread::sleep(Duration::from_millis(300));
        }

        unsafe { CloseHandle(real_thread_handle) };
    });

    let class_name = to_wide("AoostarProtoPowerWatch");
    let hinst = unsafe { GetModuleHandleW(std::ptr::null()) };
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(power_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: std::ptr::null_mut(),
        hCursor: std::ptr::null_mut(),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
    };
    unsafe { RegisterClassW(&wc) };

    let title = to_wide("AoostarProtoPowerWatchWindow");
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            200,
            200,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return Err(format!(
            "CreateWindowExW failed: win32={}",
            unsafe { GetLastError() }
        ));
    }

    println!(
        "[power-watch] hidden top-level window created (hwnd=0x{:x}); ready for sleep/wake & hot-unplug tests (Ctrl+C to exit)",
        hwnd as usize
    );

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        let res = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if res <= 0 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    Ok(())
}
