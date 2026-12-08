use crate::config::{
    BAUD_RATE, BLOCK_BYTES, DIFF_FRAME_DEADLINE_MS, FRAME_BYTES, FULL_FRAME_DEADLINE_MS,
    NUM_BLOCKS, READ_TIMEOUT_MS, RESUME_DELAY_MS, SCREEN_HEIGHT, SCREEN_WIDTH, USB_PID_STR,
    USB_VID_STR, WRITE_TIMEOUT_MS,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Devices::Communication::{
    GetCommState, PurgeComm, SetCommState, SetCommTimeouts, SetupComm, COMMTIMEOUTS, DCB,
    PURGE_RXABORT, PURGE_RXCLEAR, PURGE_TXABORT, PURGE_TXCLEAR,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, GENERIC_READ,
    GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE,
    KEY_READ, REG_SZ,
};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

pub const CMD_ON: [u8; 8] = [0xAA, 0x55, 0xAA, 0x55, 0x0B, 0x00, 0x00, 0x00];
pub const CMD_OFF: [u8; 8] = [0xAA, 0x55, 0xAA, 0x55, 0x0A, 0x00, 0x00, 0x00];
pub const FRAME_START: [u8; 16] = [
    0xAA, 0x55, 0xAA, 0x55, 0x05, 0x00, 0x00, 0x00, 0x04, 0x00, 0x0F, 0x2F, 0x00, 0x04, 0x0B,
    0x00,
];
pub const BLOCK_PREFIX: [u8; 8] = [0xAA, 0x55, 0xAA, 0x55, 0x08, 0x00, 0x00, 0x00];
pub const FRAME_END: [u8; 8] = [0xAA, 0x55, 0xAA, 0x55, 0x06, 0x00, 0x00, 0x00];

const ERROR_SEM_TIMEOUT_CODE: u32 = 121;

#[inline]
pub fn rgb888_to_rgb565_le(r: u8, g: u8, b: u8) -> [u8; 2] {
    let val: u16 = (((r & 0xF8) as u16) << 8) | (((g & 0xFC) as u16) << 3) | ((b >> 3) as u16);
    val.to_le_bytes()
}

pub fn rgb_to_rgb565_le_frame(rgb: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; FRAME_BYTES];
    for (i, px) in rgb.chunks_exact(3).enumerate() {
        let le = rgb888_to_rgb565_le(px[0], px[1], px[2]);
        out[i * 2] = le[0];
        out[i * 2 + 1] = le[1];
    }
    out
}

pub fn build_test_pattern_rgb() -> Vec<u8> {
    let mut rgb = vec![0u8; SCREEN_WIDTH * SCREEN_HEIGHT * 3];
    for y in 0..SCREEN_HEIGHT {
        for x in 0..SCREEN_WIDTH {
            let mut r = if y < 125 { 255 } else { 0 };
            let mut g = if (125..250).contains(&y) { 255 } else { 0 };
            let mut b = if y >= 250 { 255 } else { 0 };

            if (400..560).contains(&x) && (90..286).contains(&y) {
                let v = if x < 440 {
                    0
                } else if x < 480 {
                    85
                } else if x < 520 {
                    170
                } else {
                    255
                };
                r = v;
                g = v;
                b = v;
            }

            if (x < 60 && y < 18) || (x < 18 && y < 60) {
                r = 255;
                g = 255;
                b = 255;
            }
            if x >= SCREEN_WIDTH - 60 && y < 60 {
                r = 255;
                g = 255;
                b = 0;
            }
            if x < 60 && y >= SCREEN_HEIGHT - 60 && (x % 12) < 6 {
                r = 0;
                g = 255;
                b = 255;
            }
            if x >= SCREEN_WIDTH - 60 && y >= SCREEN_HEIGHT - 60 {
                let cx = SCREEN_WIDTH - 30;
                let cy = SCREEN_HEIGHT - 30;
                if (x as isize - cx as isize).abs() < 6 || (y as isize - cy as isize).abs() < 6 {
                    r = 255;
                    g = 0;
                    b = 255;
                }
            }

            let idx = (y * SCREEN_WIDTH + x) * 3;
            rgb[idx] = r;
            rgb[idx + 1] = g;
            rgb[idx + 2] = b;
        }
    }
    rgb
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

pub fn discover_aoostar_ports() -> Vec<String> {
    let mut ports = Vec::new();
    let root_path = to_wide(&format!(
        r"SYSTEM\CurrentControlSet\Enum\USB\VID_{USB_VID_STR}&PID_{USB_PID_STR}"
    ));
    let mut root_key: HKEY = std::ptr::null_mut();
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            root_path.as_ptr(),
            0,
            KEY_READ,
            &mut root_key,
        )
    };
    if rc != 0 {
        return ports;
    }

    let mut idx = 0u32;
    loop {
        let mut name_buf = [0u16; 256];
        let mut name_len = name_buf.len() as u32;
        let er = unsafe {
            RegEnumKeyExW(
                root_key,
                idx,
                name_buf.as_mut_ptr(),
                &mut name_len,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if er != 0 {
            break;
        }
        idx += 1;
        let instance_name = from_wide(&name_buf[..name_len as usize]);
        let dev_params_sub = to_wide(&format!(r"{instance_name}\Device Parameters"));
        let mut dev_key: HKEY = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(root_key, dev_params_sub.as_ptr(), 0, KEY_READ, &mut dev_key) }
            == 0
        {
            let val_name = to_wide("PortName");
            let mut val_type = 0u32;
            let mut val_buf = [0u16; 64];
            let mut val_bytes = (val_buf.len() * 2) as u32;
            if unsafe {
                RegQueryValueExW(
                    dev_key,
                    val_name.as_ptr(),
                    std::ptr::null_mut(),
                    &mut val_type,
                    val_buf.as_mut_ptr() as *mut u8,
                    &mut val_bytes,
                )
            } == 0
                && val_type == REG_SZ
            {
                let port = from_wide(&val_buf[..(val_bytes as usize / 2)]);
                if !port.is_empty() {
                    ports.push(port);
                }
            }
            unsafe { RegCloseKey(dev_key) };
        }
    }

    unsafe { RegCloseKey(root_key) };
    ports
}

pub fn resolve_port(explicit: Option<&str>) -> Result<String, String> {
    if let Some(p) = explicit {
        return Ok(p.to_string());
    }
    discover_aoostar_ports()
        .into_iter()
        .next()
        .ok_or_else(|| "no USB VID_0416&PID_90A1 serial port found in registry".to_string())
}

#[derive(Debug)]
pub enum WriteErr {
    Preempted,
    TimeoutOrAborted(u32),
    Io(u32),
}

impl std::fmt::Display for WriteErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Preempted => write!(f, "preempted"),
            Self::TimeoutOrAborted(code) => write!(f, "timeout/aborted (win32={code})"),
            Self::Io(code) => write!(f, "io error (win32={code})"),
        }
    }
}

pub struct SerialPort {
    handle: HANDLE,
    overlapped: bool,
    write_timeout_ms: u32,
    ov_event: HANDLE,
}

unsafe impl Send for SerialPort {}

impl SerialPort {
    pub fn open_with_log(
        port_name: &str,
        overlapped: bool,
        write_timeout_ms: u32,
        enable_dtr_rts: bool,
        verbose: bool,
    ) -> Result<Self, String> {
        let dev_path = if port_name.starts_with(r"\\.\") {
            port_name.to_string()
        } else {
            format!(r"\\.\{port_name}")
        };
        let wide = to_wide(&dev_path);
        let flags = if overlapped {
            FILE_FLAG_OVERLAPPED
        } else {
            FILE_ATTRIBUTE_NORMAL
        };

        if verbose {
            eprintln!("[serial-open] CreateFileW({dev_path}, overlapped={overlapped})...");
        }
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                flags,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            let err = unsafe { GetLastError() };
            return Err(format!("CreateFileW({dev_path}) failed: win32={err}"));
        }
        if verbose {
            eprintln!("[serial-open] CreateFileW ok; GetCommState...");
        }

        let mut dcb: DCB = unsafe { std::mem::zeroed() };
        dcb.DCBlength = std::mem::size_of::<DCB>() as u32;
        if unsafe { GetCommState(handle, &mut dcb) } == 0 {
            let err = unsafe { GetLastError() };
            unsafe { CloseHandle(handle) };
            return Err(format!("GetCommState failed: win32={err}"));
        }
        dcb.BaudRate = BAUD_RATE;
        dcb.ByteSize = 8;
        dcb.Parity = 0;
        dcb.StopBits = 0;
        dcb._bitfield = if enable_dtr_rts {
            (1 << 0) | (1 << 4) | (1 << 12)
        } else {
            1 << 0
        };

        if verbose {
            eprintln!("[serial-open] SetCommState(dtr_rts={enable_dtr_rts})...");
        }
        if unsafe { SetCommState(handle, &dcb) } == 0 {
            let err = unsafe { GetLastError() };
            unsafe { CloseHandle(handle) };
            return Err(format!("SetCommState(1500000 8N1) failed: win32={err}"));
        }

        let timeouts = COMMTIMEOUTS {
            ReadIntervalTimeout: 0,
            ReadTotalTimeoutMultiplier: 0,
            ReadTotalTimeoutConstant: READ_TIMEOUT_MS,
            WriteTotalTimeoutMultiplier: 0,
            WriteTotalTimeoutConstant: write_timeout_ms,
        };
        if verbose {
            eprintln!("[serial-open] SetCommTimeouts(write_ms={write_timeout_ms})...");
        }
        if unsafe { SetCommTimeouts(handle, &timeouts) } == 0 {
            let err = unsafe { GetLastError() };
            unsafe { CloseHandle(handle) };
            return Err(format!("SetCommTimeouts failed: win32={err}"));
        }

        if verbose {
            eprintln!("[serial-open] SetupComm+PurgeComm...");
        }
        unsafe {
            SetupComm(handle, 65536, 65536);
            PurgeComm(
                handle,
                PURGE_RXCLEAR | PURGE_TXCLEAR | PURGE_RXABORT | PURGE_TXABORT,
            );
        }
        if verbose {
            eprintln!("[serial-open] ready");
        }

        let ov_event = if overlapped {
            let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            if ev.is_null() {
                let err = unsafe { GetLastError() };
                unsafe { CloseHandle(handle) };
                return Err(format!("CreateEventW failed: win32={err}"));
            }
            ev
        } else {
            std::ptr::null_mut()
        };

        Ok(Self {
            handle,
            overlapped,
            write_timeout_ms,
            ov_event,
        })
    }

    pub fn raw_handle_usize(&self) -> usize {
        self.handle as usize
    }

    pub fn write_all_packet(&self, data: &[u8]) -> Result<(), WriteErr> {
        let mut offset = 0usize;
        while offset < data.len() {
            let slice = &data[offset..];
            let mut written: u32 = 0;
            if !self.overlapped {
                let ok = unsafe {
                    WriteFile(
                        self.handle,
                        slice.as_ptr(),
                        slice.len() as u32,
                        &mut written,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    let err = unsafe { GetLastError() };
                    if err == ERROR_OPERATION_ABORTED || err == ERROR_SEM_TIMEOUT_CODE {
                        return Err(WriteErr::TimeoutOrAborted(err));
                    }
                    return Err(WriteErr::Io(err));
                }
                if written == 0 {
                    return Err(WriteErr::TimeoutOrAborted(0));
                }
                offset += written as usize;
                if written < slice.len() as u32 {
                    return Err(WriteErr::TimeoutOrAborted(0));
                }
            } else {
                let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
                ov.hEvent = self.ov_event;
                let ok = unsafe {
                    WriteFile(
                        self.handle,
                        slice.as_ptr(),
                        slice.len() as u32,
                        &mut written,
                        &mut ov,
                    )
                };
                if ok == 0 {
                    let err = unsafe { GetLastError() };
                    if err != ERROR_IO_PENDING {
                        if err == ERROR_OPERATION_ABORTED || err == ERROR_SEM_TIMEOUT_CODE {
                            return Err(WriteErr::TimeoutOrAborted(err));
                        }
                        return Err(WriteErr::Io(err));
                    }
                    let wait = unsafe { WaitForSingleObject(self.ov_event, self.write_timeout_ms) };
                    match wait {
                        WAIT_OBJECT_0 => {
                            let gor =
                                unsafe { GetOverlappedResult(self.handle, &ov, &mut written, 0) };
                            if gor == 0 {
                                let gerr = unsafe { GetLastError() };
                                if gerr == ERROR_OPERATION_ABORTED {
                                    return Err(WriteErr::TimeoutOrAborted(gerr));
                                }
                                return Err(WriteErr::Io(gerr));
                            }
                        }
                        WAIT_TIMEOUT => {
                            unsafe {
                                CancelIoEx(self.handle, &ov);
                                let _ = GetOverlappedResult(self.handle, &ov, &mut written, 1);
                            }
                            return Err(WriteErr::TimeoutOrAborted(WAIT_TIMEOUT));
                        }
                        _ => {
                            let werr = unsafe { GetLastError() };
                            return Err(WriteErr::Io(werr));
                        }
                    }
                }
                if written < slice.len() as u32 {
                    return Err(WriteErr::TimeoutOrAborted(0));
                }
                offset += written as usize;
            }
        }
        Ok(())
    }

    pub fn read_up_to(&self, max_bytes: usize) -> Result<Vec<u8>, u32> {
        let mut buf = vec![0u8; max_bytes];
        let mut read: u32 = 0;
        if !self.overlapped {
            let ok = unsafe {
                ReadFile(
                    self.handle,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut read,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(unsafe { GetLastError() });
            }
            buf.truncate(read as usize);
            Ok(buf)
        } else {
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = self.ov_event;
            let ok = unsafe {
                ReadFile(
                    self.handle,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut read,
                    &mut ov,
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                if err != ERROR_IO_PENDING {
                    return Err(err);
                }
                let wait = unsafe { WaitForSingleObject(self.ov_event, 500) };
                if wait == WAIT_OBJECT_0 {
                    if unsafe { GetOverlappedResult(self.handle, &ov, &mut read, 0) } == 0 {
                        return Err(unsafe { GetLastError() });
                    }
                } else {
                    unsafe {
                        CancelIoEx(self.handle, &ov);
                        let _ = GetOverlappedResult(self.handle, &ov, &mut read, 1);
                    }
                }
            }
            buf.truncate(read as usize);
            Ok(buf)
        }
    }

    pub fn handshake(&self) -> Result<(Vec<u8>, f64), String> {
        let t0 = Instant::now();
        self.write_all_packet(&CMD_ON)
            .map_err(|e| format!("write CMD_ON failed: {e}"))?;
        let resp = self
            .read_up_to(1)
            .map_err(|e| format!("ReadFile failed: win32={e}"))?;
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok((resp, ms))
    }
}

impl Drop for SerialPort {
    fn drop(&mut self) {
        if !self.ov_event.is_null() {
            unsafe { CloseHandle(self.ov_event) };
        }
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

pub fn send_frame_blocks_batched(
    port: &SerialPort,
    frame_565: &[u8],
    baseline: Option<&[u8]>,
    preempt: Option<&AtomicBool>,
    progress_blocks: Option<&AtomicUsize>,
    deadline: Option<Duration>,
    batch_packets: usize,
    verbose_progress: bool,
) -> Result<usize, WriteErr> {
    let mut changed_indices = Vec::new();
    for idx in 0..NUM_BLOCKS {
        let start = idx * BLOCK_BYTES;
        let end = start + BLOCK_BYTES;
        let changed = match baseline {
            None => true,
            Some(base) => base[start..end] != frame_565[start..end],
        };
        if changed {
            changed_indices.push(idx);
        }
    }

    if changed_indices.is_empty() {
        return Ok(0);
    }

    let t0 = Instant::now();
    if preempt.map(|p| p.load(Ordering::Acquire)).unwrap_or(false) {
        return Err(WriteErr::Preempted);
    }
    port.write_all_packet(&FRAME_START)?;

    let batch = batch_packets.max(1);
    let mut buf = Vec::with_capacity(batch * 59);
    let mut sent = 0usize;

    for chunk in changed_indices.chunks(batch) {
        if preempt.map(|p| p.load(Ordering::Acquire)).unwrap_or(false) {
            return Err(WriteErr::Preempted);
        }
        if let Some(dl) = deadline {
            if t0.elapsed() > dl {
                if verbose_progress {
                    eprintln!(
                        "[serial-debug] frame_deadline exceeded at sent={}/{} elapsed={:.2}ms",
                        sent,
                        changed_indices.len(),
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                }
                return Err(WriteErr::TimeoutOrAborted(0xDEAD));
            }
        }
        buf.clear();
        for &idx in chunk {
            let off = (idx * BLOCK_BYTES) as u32;
            buf.extend_from_slice(&BLOCK_PREFIX);
            buf.extend_from_slice(&off.to_le_bytes());
            let src_start = idx * BLOCK_BYTES;
            buf.extend_from_slice(&frame_565[src_start..src_start + BLOCK_BYTES]);
        }
        if let Err(e) = port.write_all_packet(&buf) {
            if verbose_progress {
                eprintln!(
                    "[serial-debug] write failed at sent={}/{} batch={} elapsed={:.2}ms err={}",
                    sent,
                    changed_indices.len(),
                    chunk.len(),
                    t0.elapsed().as_secs_f64() * 1000.0,
                    e
                );
            }
            return Err(e);
        }
        sent += chunk.len();
        if let Some(prog) = progress_blocks {
            prog.store(sent, Ordering::Release);
        }
        if verbose_progress && (sent % 2048 < batch || sent == changed_indices.len()) {
            eprintln!(
                "[serial-prog] sent={}/{} elapsed={:.2}ms",
                sent,
                changed_indices.len(),
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
    }

    if preempt.map(|p| p.load(Ordering::Acquire)).unwrap_or(false) {
        return Err(WriteErr::Preempted);
    }
    port.write_all_packet(&FRAME_END)?;
    Ok(changed_indices.len())
}

// ---------- Production Daemon Mailbox & High-Priority Control ----------

#[derive(Default)]
struct MailboxInner {
    latest: Option<Vec<u8>>,
}

pub struct LatestFrameMailbox {
    inner: Mutex<MailboxInner>,
    cvar: Condvar,
}

impl Default for LatestFrameMailbox {
    fn default() -> Self {
        Self::new()
    }
}

impl LatestFrameMailbox {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(MailboxInner::default()),
            cvar: Condvar::new(),
        }
    }

    pub fn publish(&self, frame_565: Vec<u8>) {
        if let Ok(mut g) = self.inner.lock() {
            g.latest = Some(frame_565);
            self.cvar.notify_all();
        }
    }

    pub fn notify_wake(&self) {
        if let Ok(_g) = self.inner.lock() {
            self.cvar.notify_all();
        }
    }

    pub fn take_wait(&self, timeout: Duration) -> Option<Vec<u8>> {
        if let Ok(mut g) = self.inner.lock() {
            if g.latest.is_none() {
                let (ng, _) = self.cvar.wait_timeout(g, timeout).ok()?;
                g = ng;
            }
            g.latest.take()
        } else {
            None
        }
    }
}

#[derive(Debug, Default)]
struct SerialControlInner {
    suspended: bool,
    pending_resume: bool,
    manual_off: bool,
    pending_power_on: bool,
    force_full_refresh: bool,
    shutdown: bool,
}

pub struct SerialControl {
    preempt: AtomicBool,
    ctrl: Mutex<SerialControlInner>,
    cvar: Condvar,
    mailbox: Arc<LatestFrameMailbox>,
    pub connected: AtomicBool,
    pub display_on: AtomicBool,
}

impl SerialControl {
    pub fn new(mailbox: Arc<LatestFrameMailbox>) -> Arc<Self> {
        Arc::new(Self {
            preempt: AtomicBool::new(false),
            ctrl: Mutex::new(SerialControlInner::default()),
            cvar: Condvar::new(),
            mailbox,
            connected: AtomicBool::new(false),
            display_on: AtomicBool::new(true),
        })
    }

    pub fn on_suspend(&self) {
        self.preempt.store(true, Ordering::Release);
        if let Ok(mut st) = self.ctrl.lock() {
            st.suspended = true;
            st.pending_resume = false;
            self.cvar.notify_all();
        }
        self.mailbox.notify_wake();
    }

    pub fn on_resume(&self) {
        if let Ok(mut st) = self.ctrl.lock() {
            if st.suspended {
                st.suspended = false;
                st.pending_resume = true;
                self.cvar.notify_all();
            }
        }
        self.mailbox.notify_wake();
    }

    pub fn toggle_manual_power(&self) -> bool {
        let mut now_off = false;
        self.preempt.store(true, Ordering::Release);
        if let Ok(mut st) = self.ctrl.lock() {
            st.manual_off = !st.manual_off;
            now_off = st.manual_off;
            if !now_off {
                st.pending_power_on = true;
                st.force_full_refresh = true;
            }
            self.display_on.store(!now_off, Ordering::Release);
            self.cvar.notify_all();
        }
        self.mailbox.notify_wake();
        !now_off
    }

    pub fn force_full_refresh(&self) {
        if let Ok(mut st) = self.ctrl.lock() {
            st.force_full_refresh = true;
            self.cvar.notify_all();
        }
        self.mailbox.notify_wake();
    }

    pub fn shutdown(&self) {
        self.preempt.store(true, Ordering::Release);
        if let Ok(mut st) = self.ctrl.lock() {
            st.shutdown = true;
            self.cvar.notify_all();
        }
        self.mailbox.notify_wake();
    }
}

pub fn run_serial_worker(
    explicit_port: Option<String>,
    control: Arc<SerialControl>,
    mailbox: Arc<LatestFrameMailbox>,
) {
    let mut port: Option<SerialPort> = None;
    let mut committed_baseline: Option<Vec<u8>> = None;
    let mut last_frame: Option<Vec<u8>> = None;
    let mut manual_off_sent = false;
    let backoff_secs = [1u64, 2, 5];
    let mut backoff_idx = 0usize;

    loop {
        let (suspended, pending_resume, manual_off, pending_power_on, force_refresh, shutdown) = {
            let mut st = control.ctrl.lock().unwrap();
            let snap = (
                st.suspended,
                st.pending_resume,
                st.manual_off,
                st.pending_power_on,
                st.force_full_refresh,
                st.shutdown,
            );
            st.pending_resume = false;
            st.pending_power_on = false;
            st.force_full_refresh = false;
            snap
        };

        if shutdown {
            if let Some(p) = port.take() {
                let _ = p.write_all_packet(&CMD_OFF);
                drop(p);
            }
            control.connected.store(false, Ordering::Release);
            break;
        }

        if suspended {
            if let Some(p) = port.take() {
                let _ = p.write_all_packet(&CMD_OFF);
                drop(p);
            }
            committed_baseline = None;
            control.connected.store(false, Ordering::Release);

            let mut st = control.ctrl.lock().unwrap();
            while st.suspended && !st.shutdown {
                st = control.cvar.wait(st).unwrap();
            }
            continue;
        }

        if pending_resume {
            std::thread::sleep(Duration::from_millis(RESUME_DELAY_MS));
            control.preempt.store(false, Ordering::Release);
            committed_baseline = None;
            backoff_idx = 0;
        }

        if manual_off {
            if !manual_off_sent {
                if let Some(ref p) = port {
                    let _ = p.write_all_packet(&CMD_OFF);
                }
                committed_baseline = None;
                manual_off_sent = true;
            }
            let mut st = control.ctrl.lock().unwrap();
            while st.manual_off && !st.suspended && !st.shutdown {
                st = control.cvar.wait(st).unwrap();
            }
            continue;
        } else if manual_off_sent {
            manual_off_sent = false;
            control.preempt.store(false, Ordering::Release);
        }

        if pending_power_on {
            control.preempt.store(false, Ordering::Release);
            if let Some(ref p) = port {
                if p.handshake().is_err() {
                    port = None;
                    control.connected.store(false, Ordering::Release);
                }
            }
            committed_baseline = None;
        }

        if force_refresh {
            committed_baseline = None;
        }

        if port.is_none() {
            let port_name = match resolve_port(explicit_port.as_deref()) {
                Ok(n) => n,
                Err(_) => {
                    control.connected.store(false, Ordering::Release);
                    let wait_s = backoff_secs[backoff_idx.min(backoff_secs.len() - 1)];
                    backoff_idx = (backoff_idx + 1).min(backoff_secs.len() - 1);
                    let st = control.ctrl.lock().unwrap();
                    let _ = control.cvar.wait_timeout(st, Duration::from_secs(wait_s));
                    continue;
                }
            };

            match SerialPort::open_with_log(&port_name, false, WRITE_TIMEOUT_MS, true, false) {
                Ok(p) => match p.handshake() {
                    Ok((resp, _)) if resp.contains(&b'A') => {
                        port = Some(p);
                        committed_baseline = None;
                        backoff_idx = 0;
                        control.preempt.store(false, Ordering::Release);
                        control.connected.store(true, Ordering::Release);
                    }
                    _ => {
                        drop(p);
                        control.connected.store(false, Ordering::Release);
                        let wait_s = backoff_secs[backoff_idx.min(backoff_secs.len() - 1)];
                        backoff_idx = (backoff_idx + 1).min(backoff_secs.len() - 1);
                        let st = control.ctrl.lock().unwrap();
                        let _ = control.cvar.wait_timeout(st, Duration::from_secs(wait_s));
                        continue;
                    }
                },
                Err(_) => {
                    control.connected.store(false, Ordering::Release);
                    let wait_s = backoff_secs[backoff_idx.min(backoff_secs.len() - 1)];
                    backoff_idx = (backoff_idx + 1).min(backoff_secs.len() - 1);
                    let st = control.ctrl.lock().unwrap();
                    let _ = control.cvar.wait_timeout(st, Duration::from_secs(wait_s));
                    continue;
                }
            }
        }

        // Wait for latest rendered frame, or re-send last_frame immediately if baseline invalidated
        let frame_to_send = if let Some(new_frame) = mailbox.take_wait(Duration::from_millis(120)) {
            last_frame = Some(new_frame);
            last_frame.as_ref()
        } else if committed_baseline.is_none() {
            last_frame.as_ref()
        } else {
            None
        };

        let Some(frame) = frame_to_send else {
            continue;
        };
        let Some(ref p) = port else {
            continue;
        };

        let dl_ms = if committed_baseline.is_some() {
            DIFF_FRAME_DEADLINE_MS
        } else {
            FULL_FRAME_DEADLINE_MS
        };

        match send_frame_blocks_batched(
            p,
            frame,
            committed_baseline.as_deref(),
            Some(&control.preempt),
            None,
            Some(Duration::from_millis(dl_ms)),
            1,
            false,
        ) {
            Ok(_blocks) => {
                committed_baseline = Some(frame.clone());
            }
            Err(WriteErr::Preempted) => {
                // Strategy 2 (end-then-off): close half-frame cleanly then power off
                let _ = p.write_all_packet(&FRAME_END);
                let (is_susp, is_off, is_shut) = {
                    let st = control.ctrl.lock().unwrap();
                    (st.suspended, st.manual_off, st.shutdown)
                };
                if is_susp || is_off || is_shut {
                    let _ = p.write_all_packet(&CMD_OFF);
                    if is_off {
                        manual_off_sent = true;
                    }
                }
                committed_baseline = None;
            }
            Err(WriteErr::TimeoutOrAborted(_)) | Err(WriteErr::Io(_)) => {
                committed_baseline = None;
                port = None;
                control.connected.store(false, Ordering::Release);
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_protocol_opcodes_match_original_binary() {
        assert_eq!(CMD_ON, [0xAA, 0x55, 0xAA, 0x55, 0x0B, 0x00, 0x00, 0x00]);
        assert_eq!(CMD_OFF, [0xAA, 0x55, 0xAA, 0x55, 0x0A, 0x00, 0x00, 0x00]);
        assert_eq!(
            FRAME_START,
            [
                0xAA, 0x55, 0xAA, 0x55, 0x05, 0x00, 0x00, 0x00, 0x04, 0x00, 0x0F, 0x2F, 0x00, 0x04,
                0x0B, 0x00
            ]
        );
        assert_eq!(BLOCK_PREFIX, [0xAA, 0x55, 0xAA, 0x55, 0x08, 0x00, 0x00, 0x00]);
        assert_eq!(FRAME_END, [0xAA, 0x55, 0xAA, 0x55, 0x06, 0x00, 0x00, 0x00]);

        let idx = 3usize;
        let off = (idx * BLOCK_BYTES) as u32;
        let mut pkt = Vec::with_capacity(59);
        pkt.extend_from_slice(&BLOCK_PREFIX);
        pkt.extend_from_slice(&off.to_le_bytes());
        pkt.extend_from_slice(&[0x5A; BLOCK_BYTES]);
        assert_eq!(pkt.len(), 59);
        assert_eq!(pkt[4], 0x08);
        assert_eq!(&pkt[8..12], &(141u32).to_le_bytes());
    }
}
