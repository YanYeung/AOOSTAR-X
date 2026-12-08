use crate::config::SINGLE_INSTANCE_MUTEX;
use crate::protocol::SerialControl;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIcon, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW, KillTimer, PostMessageW,
    PostQuitMessage, RegisterClassW, SetForegroundWindow, SetTimer, TrackPopupMenu,
    TranslateMessage, CW_USEDEFAULT, HICON, MF_SEPARATOR, MF_STRING, MSG,
    PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    WM_APP, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK,
    WM_POWERBROADCAST, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

const WM_TRAYICON: u32 = WM_APP + 1;
const ID_TRAY_TOGGLE_POWER: usize = 1001;
const ID_TRAY_FORCE_REFRESH: usize = 1002;
const ID_TRAY_EXIT: usize = 1003;
const TIMER_AUTO_EXIT_ID: usize = 1;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

pub fn acquire_single_instance() -> Result<SingleInstanceGuard, String> {
    let name = to_wide(SINGLE_INSTANCE_MUTEX);
    let handle = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
    if handle.is_null() {
        return Err(format!("CreateMutexW failed: win32={}", unsafe {
            GetLastError()
        }));
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(handle) };
        return Err("another aoostar-screen instance is already running".to_string());
    }
    Ok(SingleInstanceGuard { handle })
}

pub fn hide_console_if_standalone() {
    let mut pids = [0u32; 4];
    let count = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), 4) };
    if count == 1 {
        unsafe { FreeConsole() };
    }
}

struct TrayCtx {
    control: Arc<SerialControl>,
    shutdown_flag: Arc<AtomicBool>,
    hicon_usize: usize,
}

static TRAY_CTX: Mutex<Option<TrayCtx>> = Mutex::new(None);

fn create_tray_icon(hinst: windows_sys::Win32::Foundation::HINSTANCE) -> HICON {
    // 16x16 BGRA icon: dark rounded screen frame + cyan bar + green status dot
    let mut and_mask = [0u8; 16 * 2]; // 16 rows * 2 bytes (1bpp)
    let mut xor_bgra = [0u8; 16 * 16 * 4];
    for y in 0..16usize {
        for x in 0..16usize {
            let idx = (y * 16 + x) * 4;
            let border = x == 0 || x == 15 || y <= 1 || y >= 14;
            let (b, g, r, a) = if border {
                (61, 54, 48, 255)
            } else if (11..=13).contains(&x) && (10..=12).contains(&y) {
                (80, 185, 63, 255) // green status dot
            } else if (3..=12).contains(&x) && (4..=5).contains(&y) {
                (253, 139, 56, 255) // blue header bar
            } else if (3..=9).contains(&x) && (7..=11).contains(&y) {
                (207, 197, 57, 255) // cyan widget block
            } else {
                (23, 17, 13, 255) // dark background
            };
            xor_bgra[idx] = b;
            xor_bgra[idx + 1] = g;
            xor_bgra[idx + 2] = r;
            xor_bgra[idx + 3] = a;
        }
    }
    let _ = &mut and_mask;
    unsafe { CreateIcon(hinst, 16, 16, 1, 32, and_mask.as_ptr(), xor_bgra.as_ptr()) }
}

fn show_tray_menu(hwnd: HWND) {
    let display_on = TRAY_CTX
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|c| c.control.display_on.load(Ordering::Acquire)))
        .unwrap_or(true);

    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let toggle_text = to_wide(if display_on { "关闭副屏" } else { "开启副屏" });
        let refresh_text = to_wide("强制全量刷新");
        let exit_text = to_wide("退出");

        AppendMenuW(menu, MF_STRING, ID_TRAY_TOGGLE_POWER, toggle_text.as_ptr());
        AppendMenuW(menu, MF_STRING, ID_TRAY_FORCE_REFRESH, refresh_text.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(menu, MF_STRING, ID_TRAY_EXIT, exit_text.as_ptr());

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        DestroyMenu(menu);
    }
}

unsafe extern "system" fn daemon_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_POWERBROADCAST => {
            let wp = wparam as u32;
            if let Ok(guard) = TRAY_CTX.lock() {
                if let Some(ctx) = guard.as_ref() {
                    if wp == PBT_APMSUSPEND {
                        ctx.control.on_suspend();
                    } else if wp == PBT_APMRESUMEAUTOMATIC || wp == PBT_APMRESUMESUSPEND {
                        ctx.control.on_resume();
                    }
                }
            }
            1
        }
        WM_TRAYICON => {
            let ev = (lparam & 0xFFFF) as u32;
            if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                show_tray_menu(hwnd);
            } else if ev == WM_LBUTTONDBLCLK {
                if let Ok(guard) = TRAY_CTX.lock() {
                    if let Some(ctx) = guard.as_ref() {
                        ctx.control.force_full_refresh();
                    }
                }
            }
            0
        }
        WM_COMMAND => {
            let cmd_id = (wparam & 0xFFFF) as usize;
            match cmd_id {
                ID_TRAY_TOGGLE_POWER => {
                    if let Ok(guard) = TRAY_CTX.lock() {
                        if let Some(ctx) = guard.as_ref() {
                            ctx.control.toggle_manual_power();
                        }
                    }
                }
                ID_TRAY_FORCE_REFRESH => {
                    if let Ok(guard) = TRAY_CTX.lock() {
                        if let Some(ctx) = guard.as_ref() {
                            ctx.control.force_full_refresh();
                        }
                    }
                }
                ID_TRAY_EXIT => {
                    PostMessageW(hwnd, WM_CLOSE, 0, 0);
                }
                _ => {}
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_AUTO_EXIT_ID {
                KillTimer(hwnd, TIMER_AUTO_EXIT_ID);
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
            0
        }
        WM_CLOSE => {
            if let Ok(mut guard) = TRAY_CTX.lock() {
                if let Some(ctx) = guard.take() {
                    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
                    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                    nid.hWnd = hwnd;
                    nid.uID = 1;
                    Shell_NotifyIconW(NIM_DELETE, &nid);
                    if ctx.hicon_usize != 0 {
                        DestroyIcon(ctx.hicon_usize as HICON);
                    }
                    ctx.shutdown_flag.store(true, Ordering::Release);
                    ctx.control.shutdown();
                }
            }
            PostQuitMessage(0);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn run_power_tray_loop(
    control: Arc<SerialControl>,
    shutdown_flag: Arc<AtomicBool>,
    auto_exit_secs: Option<u64>,
) -> Result<(), String> {
    let hinst = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class_name = to_wide("AoostarScreenDaemonWindowClass");
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(daemon_wnd_proc),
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

    let title = to_wide("AOOSTAR-X Agent Screen");
    // Regular hidden top-level window (NOT HWND_MESSAGE) so WM_POWERBROADCAST is delivered.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            240,
            240,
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

    let hicon = create_tray_icon(hinst);
    {
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = hicon;
        let tip = to_wide("AOOSTAR-X Agent 副屏监控");
        let n = tip.len().min(nid.szTip.len());
        nid.szTip[..n].copy_from_slice(&tip[..n]);
        unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
    }

    if let Ok(mut guard) = TRAY_CTX.lock() {
        *guard = Some(TrayCtx {
            control,
            shutdown_flag,
            hicon_usize: hicon as usize,
        });
    }

    if let Some(secs) = auto_exit_secs {
        let ms = (secs.max(1) * 1000).min(u32::MAX as u64) as u32;
        unsafe { SetTimer(hwnd, TIMER_AUTO_EXIT_ID, ms, None) };
    }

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
