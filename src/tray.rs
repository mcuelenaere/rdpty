//! Native Win32 system tray agent for `rdpty`.
//!
//! Runs a hidden top-level message window on the main thread (handling tray
//! icon updates, context menu actions, `TaskbarCreated` recovery,
//! `WM_WTSSESSION_CHANGE` RDP connect/disconnect notifications, and
//! `WM_ENDSESSION` clean exit) while a background worker thread serves DVC
//! ConPTY sessions.

use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HGDIOBJ, RGBQUAD,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW,
    SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu, TranslateMessage, UnregisterClassW,
    CREATESTRUCTW, GWLP_USERDATA, HICON, ICONINFO, MF_CHECKED, MF_DISABLED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, SM_CXSMICON, SM_CYSMICON, SW_SHOWNORMAL,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WM_CLOSE, WM_COMMAND,
    WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_LBUTTONUP, WM_NCCREATE, WM_NULL,
    WM_QUERYENDSESSION, WM_RBUTTONUP, WM_USER, WM_WTSSESSION_CHANGE, WNDCLASSEXW, WS_OVERLAPPED,
    WTS_REMOTE_CONNECT, WTS_REMOTE_DISCONNECT, WTS_SESSION_LOGOFF, WTS_SESSION_LOGON,
    WTS_SESSION_UNLOCK,
};

use crate::autostart::{self, TRAY_WINDOW_CLASS};
use crate::bridge::{
    run_session_with_control, AgentState, SessionConfig, SessionControl, SessionError, WaitOutcome,
};
use crate::icon::{render_tray_icon_bgra, IconBadge};
use crate::log::{self, ErrorDeduplicator};
use crate::win32::{is_active_rdp_session, last_os_error, win_error, OwnedHandle};

const TRAY_ICON_ID: u32 = 1;
const WM_APP_TRAY: u32 = WM_USER + 1;
const WM_APP_STATE_UPDATE: u32 = WM_USER + 2;

const IDM_STATUS: usize = 1001;
const IDM_DISCONNECT: usize = 1002;
const IDM_RETRY: usize = 1003;
const IDM_OPEN_LOG: usize = 1004;
const IDM_AUTOSTART: usize = 1005;
const IDM_QUIT: usize = 1006;

#[derive(Debug, Clone)]
pub struct TrayConfig {
    pub session: SessionConfig,
    pub retry_ms: u32,
    pub autostart_args: Vec<String>,
}

struct TrayIcons {
    idle: HICON,
    listening: HICON,
    connected: HICON,
    error: HICON,
}

impl TrayIcons {
    fn create() -> io::Result<Self> {
        let cx = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64) as usize;
        let cy = unsafe { GetSystemMetrics(SM_CYSMICON) }.clamp(16, 64) as usize;
        let size = cx.max(cy);

        let idle = create_hicon(size, IconBadge::Idle)?;
        let listening = match create_hicon(size, IconBadge::Listening) {
            Ok(h) => h,
            Err(e) => {
                unsafe {
                    let _ = DestroyIcon(idle);
                }
                return Err(e);
            }
        };
        let connected = match create_hicon(size, IconBadge::Connected) {
            Ok(h) => h,
            Err(e) => {
                unsafe {
                    let _ = DestroyIcon(idle);
                    let _ = DestroyIcon(listening);
                }
                return Err(e);
            }
        };
        let error = match create_hicon(size, IconBadge::Error) {
            Ok(h) => h,
            Err(e) => {
                unsafe {
                    let _ = DestroyIcon(idle);
                    let _ = DestroyIcon(listening);
                    let _ = DestroyIcon(connected);
                }
                return Err(e);
            }
        };

        Ok(Self {
            idle,
            listening,
            connected,
            error,
        })
    }

    fn for_state(&self, state: &AgentState) -> HICON {
        match state {
            AgentState::WaitingForRdp | AgentState::UnsupportedClient { .. } => self.idle,
            AgentState::Listening { .. } => self.listening,
            AgentState::Connected { .. } => self.connected,
            AgentState::Error { .. } => self.error,
        }
    }
}

impl Drop for TrayIcons {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyIcon(self.idle);
            let _ = DestroyIcon(self.listening);
            let _ = DestroyIcon(self.connected);
            let _ = DestroyIcon(self.error);
        }
    }
}

struct TrayWindowState {
    control: Arc<SessionControl>,
    shared_state: Arc<Mutex<AgentState>>,
    icons: TrayIcons,
    taskbar_created_msg: u32,
    autostart_args: Vec<String>,
    tray_added: bool,
    wts_registered: bool,
}

/// Run `rdpty` as a single-instance background tray agent.
pub fn run_tray(config: TrayConfig) -> io::Result<()> {
    let _single_instance = match acquire_single_instance(&config.session.channel_name)? {
        Some(handle) => handle,
        None => {
            log::info(&format!(
                "another rdpty tray instance is already running for channel {:?}; exiting",
                config.session.channel_name
            ));
            return Ok(());
        }
    };

    log::info(&format!(
        "starting rdpty tray agent (channel={:?}, cmd={:?}, wait_for_start={})",
        config.session.channel_name, config.session.command, config.session.wait_for_start
    ));

    let control = SessionControl::new()?;
    let initial_state = AgentState::WaitingForRdp;
    let shared_state = Arc::new(Mutex::new(initial_state));
    let icons = TrayIcons::create()?;

    let hinstance: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map_err(|e| win_error("GetModuleHandleW", e))?
        .into();
    let class_name = HSTRING::from(TRAY_WINDOW_CLASS);

    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_proc),
        hInstance: hinstance,
        hIcon: icons.listening,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        hIconSm: icons.listening,
        ..Default::default()
    };

    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        return Err(last_os_error("RegisterClassExW"));
    }

    let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };

    let boxed_state = Box::new(TrayWindowState {
        control: Arc::clone(&control),
        shared_state: Arc::clone(&shared_state),
        icons,
        taskbar_created_msg,
        autostart_args: config.autostart_args.clone(),
        tray_added: false,
        wts_registered: false,
    });
    let state_ptr = Box::into_raw(boxed_state);

    let hwnd = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            &class_name,
            w!("rdpty"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            Some(state_ptr as *const c_void),
        )
    } {
        Ok(h) => h,
        Err(e) => {
            unsafe {
                drop(Box::from_raw(state_ptr));
                let _ = UnregisterClassW(&class_name, Some(hinstance));
            }
            return Err(win_error("CreateWindowExW", e));
        }
    };

    // Register WTS session change notifications and add initial tray icon.
    unsafe {
        let st = &mut *state_ptr;
        match WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) {
            Ok(()) => st.wts_registered = true,
            Err(e) => log::error(&format!("WTSRegisterSessionNotification failed: {e}")),
        }
        add_or_update_tray_icon(hwnd, st);
    }

    // Spawn background DVC / ConPTY worker thread.
    let worker_control = Arc::clone(&control);
    let worker_state = Arc::clone(&shared_state);
    let worker_session = config.session.clone();
    let worker_retry_ms = config.retry_ms.max(500);
    let hwnd_raw = hwnd.0 as usize;

    let worker = thread::spawn(move || {
        worker_loop(
            hwnd_raw,
            worker_session,
            worker_retry_ms,
            worker_control,
            worker_state,
        );
    });

    // Standard Win32 message loop.
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Ensure worker thread exits cleanly before dropping state and exiting.
    control.request_shutdown();
    let _ = worker.join();

    unsafe {
        drop(Box::from_raw(state_ptr));
        let _ = UnregisterClassW(&class_name, Some(hinstance));
    }

    log::info("rdpty tray agent stopped");
    Ok(())
}

fn worker_loop(
    hwnd_raw: usize,
    session_cfg: SessionConfig,
    retry_ms: u32,
    control: Arc<SessionControl>,
    shared_state: Arc<Mutex<AgentState>>,
) {
    const MAX_STANDBY_BACKOFF_MS: u32 = 60_000;
    const MAX_ERROR_BACKOFF_MS: u32 = 30_000;
    // Allow 2 quick post-connect probes before settling into calm Standby,
    // covering clients whose DRDYNVC handshake finishes just after logon.
    const UNSUPPORTED_GRACE_ATTEMPTS: u32 = 2;

    let mut dedup = ErrorDeduplicator::new();
    let mut unavailable_attempts: u32 = 0;
    let mut standby_logged = false;
    let mut backoff_ms = retry_ms.max(500);

    let publish_state = {
        let shared = Arc::clone(&shared_state);
        Arc::new(move |new_state: AgentState| {
            let mut changed = false;
            {
                let mut guard = match shared.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                if *guard != new_state {
                    *guard = new_state;
                    changed = true;
                }
            }
            if changed {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(hwnd_raw as *mut c_void)),
                        WM_APP_STATE_UPDATE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        })
    };

    while !control.is_shutdown() {
        if !is_active_rdp_session() {
            if let Some(note) = dedup.reset() {
                log::info(&note);
            }
            unavailable_attempts = 0;
            standby_logged = false;
            backoff_ms = retry_ms.max(500);
            publish_state(AgentState::WaitingForRdp);
            // Sleep quietly until WTS_REMOTE_CONNECT wakes us (with a 30s fallback check).
            if control.wait_or_wake(30_000) == WaitOutcome::Shutdown {
                break;
            }
            continue;
        }

        let started_at = Instant::now();
        let saw_connection = Arc::new(AtomicBool::new(false));
        let saw_listening = Arc::new(AtomicBool::new(false));
        let on_state: Arc<dyn Fn(AgentState) + Send + Sync> = {
            let publish = Arc::clone(&publish_state);
            let conn = Arc::clone(&saw_connection);
            let listen = Arc::clone(&saw_listening);
            Arc::new(move |st: AgentState| {
                if st.is_connected() {
                    conn.store(true, Ordering::Release);
                }
                if matches!(
                    st,
                    AgentState::Listening { .. } | AgentState::Connected { .. }
                ) {
                    listen.store(true, Ordering::Release);
                }
                publish(st);
            })
        };

        let result = run_session_with_control(&session_cfg, &control, on_state);
        if saw_listening.load(Ordering::Acquire) {
            unavailable_attempts = 0;
            standby_logged = false;
            backoff_ms = retry_ms.max(500);
            if let Some(note) = dedup.reset() {
                log::info(&note);
            }
        }

        match result {
            Ok(_) => {
                if let Some(note) = dedup.reset() {
                    log::info(&note);
                }
                unavailable_attempts = 0;
                standby_logged = false;
                if control.is_shutdown() {
                    break;
                }
                let pause_ms = if saw_connection.load(Ordering::Acquire)
                    || started_at.elapsed().as_secs() >= 2
                {
                    backoff_ms = retry_ms.max(500);
                    retry_ms.min(1000)
                } else {
                    let delay = backoff_ms;
                    backoff_ms = backoff_ms.saturating_mul(2).min(MAX_ERROR_BACKOFF_MS);
                    delay
                };
                match control.wait_or_wake(pause_ms) {
                    WaitOutcome::Shutdown => break,
                    WaitOutcome::Woken => backoff_ms = retry_ms.max(500),
                    WaitOutcome::Timeout => {}
                }
            }
            Err(SessionError::ChannelUnavailable { channel, os_code }) => {
                if control.is_shutdown() {
                    break;
                }
                if !is_active_rdp_session() {
                    unavailable_attempts = 0;
                    standby_logged = false;
                    backoff_ms = retry_ms.max(500);
                    publish_state(AgentState::WaitingForRdp);
                    continue;
                }

                unavailable_attempts = unavailable_attempts.saturating_add(1);
                let delay_ms = if unavailable_attempts <= UNSUPPORTED_GRACE_ATTEMPTS {
                    // Brief initial retries right after connect/startup.
                    1000 * unavailable_attempts
                } else {
                    if !standby_logged {
                        log::info(&format!(
                            "RDP client does not support DVC {channel:?} (Win32 error {os_code}); \
                             standing by until reconnect"
                        ));
                        standby_logged = true;
                    }
                    publish_state(AgentState::UnsupportedClient { channel });
                    let delay = backoff_ms.max(4_000);
                    backoff_ms = delay.saturating_mul(2).min(MAX_STANDBY_BACKOFF_MS);
                    delay
                };

                match control.wait_or_wake(delay_ms) {
                    WaitOutcome::Shutdown => break,
                    WaitOutcome::Woken => {
                        // Reconnected or user clicked "Retry Connection": probe fresh immediately.
                        unavailable_attempts = 0;
                        standby_logged = false;
                        backoff_ms = retry_ms.max(500);
                    }
                    WaitOutcome::Timeout => {}
                }
            }
            Err(SessionError::Io(e)) => {
                if control.is_shutdown() {
                    break;
                }
                unavailable_attempts = 0;
                standby_logged = false;
                let err_msg = e.to_string();
                if let Some(to_log) = dedup.record(&err_msg) {
                    log::error(&format!("session error: {to_log}"));
                }
                if is_active_rdp_session() {
                    publish_state(AgentState::Error { message: err_msg });
                } else {
                    publish_state(AgentState::WaitingForRdp);
                }
                let delay = backoff_ms;
                backoff_ms = backoff_ms.saturating_mul(2).min(MAX_ERROR_BACKOFF_MS);
                match control.wait_or_wake(delay) {
                    WaitOutcome::Shutdown => break,
                    WaitOutcome::Woken => backoff_ms = retry_ms.max(500),
                    WaitOutcome::Timeout => {}
                }
            }
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = lparam.0 as *const CREATESTRUCTW;
        if !cs.is_null() {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayWindowState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let state = &mut *ptr;

    if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
        log::info("explorer taskbar recreated; restoring tray icon");
        state.tray_added = false;
        add_or_update_tray_icon(hwnd, state);
        return LRESULT(0);
    }

    match msg {
        WM_APP_TRAY => {
            let event = (lparam.0 as u32) & 0xFFFF;
            if event == WM_RBUTTONUP || event == WM_CONTEXTMENU || event == WM_LBUTTONUP {
                show_context_menu(hwnd, state);
            }
            LRESULT(0)
        }
        WM_APP_STATE_UPDATE => {
            add_or_update_tray_icon(hwnd, state);
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd_id = wparam.0 & 0xFFFF;
            handle_menu_command(hwnd, state, cmd_id);
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE => {
            match wparam.0 as u32 {
                WTS_REMOTE_CONNECT | WTS_SESSION_UNLOCK | WTS_SESSION_LOGON => {
                    log::info(&format!(
                        "WTS session notification 0x{:x}; waking DVC worker",
                        wparam.0
                    ));
                    state.control.wake();
                }
                WTS_REMOTE_DISCONNECT | WTS_SESSION_LOGOFF => {
                    log::info(&format!(
                        "WTS session notification 0x{:x}; cancelling active DVC",
                        wparam.0
                    ));
                    state.control.request_disconnect();
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                log::info("Windows session ending; shutting down rdpty");
                state.control.request_shutdown();
                remove_tray_icon(hwnd, state);
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            state.control.request_shutdown();
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            state.control.request_shutdown();
            remove_tray_icon(hwnd, state);
            if state.wts_registered {
                let _ = WTSUnRegisterSessionNotification(hwnd);
                state.wts_registered = false;
            }
            // Clear user data before returning so no message can touch freed memory later.
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn add_or_update_tray_icon(hwnd: HWND, state: &mut TrayWindowState) {
    let snapshot = {
        let guard = match state.shared_state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.clone()
    };

    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: state.icons.for_state(&snapshot),
        ..Default::default()
    };
    write_tooltip(&mut nid.szTip, &snapshot.tooltip());

    if state.tray_added {
        if !Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool()
            && !Shell_NotifyIconW(NIM_ADD, &nid).as_bool()
        {
            state.tray_added = false;
        }
    } else if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
        state.tray_added = true;
    }
}

unsafe fn remove_tray_icon(hwnd: HWND, state: &mut TrayWindowState) {
    if !state.tray_added {
        return;
    }
    let nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    };
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    state.tray_added = false;
}

unsafe fn show_context_menu(hwnd: HWND, state: &TrayWindowState) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };

    let snapshot = {
        let guard = match state.shared_state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.clone()
    };

    let status_h = HSTRING::from(snapshot.menu_label());
    let _ = AppendMenuW(
        menu,
        MF_STRING | MF_DISABLED | MF_GRAYED,
        IDM_STATUS,
        &status_h,
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

    let active_shells = snapshot.active_shells();
    let disconnect_flags = if active_shells > 0 {
        MF_STRING
    } else {
        MF_STRING | MF_DISABLED | MF_GRAYED
    };
    let disconnect_label = if active_shells > 1 {
        format!("Disconnect All Sessions ({active_shells})")
    } else {
        "Disconnect Active Session".to_string()
    };
    let disconnect_h = HSTRING::from(disconnect_label);
    let _ = AppendMenuW(menu, disconnect_flags, IDM_DISCONNECT, &disconnect_h);

    let retry_flags = if snapshot.is_connected() {
        MF_STRING | MF_DISABLED | MF_GRAYED
    } else {
        MF_STRING
    };
    let _ = AppendMenuW(menu, retry_flags, IDM_RETRY, w!("Retry Connection"));
    let _ = AppendMenuW(menu, MF_STRING, IDM_OPEN_LOG, w!("Open Log File"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

    let autostart_flags = if autostart::is_enabled() {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING | MF_UNCHECKED
    };
    let _ = AppendMenuW(
        menu,
        autostart_flags,
        IDM_AUTOSTART,
        w!("Start at Windows Sign-in"),
    );

    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, IDM_QUIT, w!("Quit"));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);

    // Per Win32 shell guidelines, set foreground before TrackPopupMenu and
    // post a dummy WM_NULL afterward so the menu dismisses reliably.
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(
        menu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        None,
        hwnd,
        None,
    );
    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
}

unsafe fn handle_menu_command(hwnd: HWND, state: &mut TrayWindowState, cmd_id: usize) {
    match cmd_id {
        IDM_DISCONNECT => {
            log::info("user requested disconnect from tray menu");
            state.control.request_disconnect();
        }
        IDM_RETRY => {
            log::info("user requested immediate retry from tray menu");
            state.control.wake();
        }
        IDM_OPEN_LOG => {
            let path = log::ensure_log_file();
            let file = HSTRING::from(path.as_os_str());
            ShellExecuteW(
                Some(hwnd),
                w!("open"),
                &file,
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
        IDM_AUTOSTART => {
            if autostart::is_enabled() {
                match autostart::disable() {
                    Ok(_) => log::info("disabled sign-in autostart from tray menu"),
                    Err(e) => log::error(&format!("failed to disable autostart: {e}")),
                }
            } else {
                match std::env::current_exe()
                    .and_then(|exe| autostart::enable(&exe, &state.autostart_args))
                {
                    Ok(cmd) => log::info(&format!("enabled sign-in autostart: {cmd}")),
                    Err(e) => log::error(&format!("failed to enable autostart: {e}")),
                }
            }
        }
        IDM_QUIT => {
            log::info("user requested Quit from tray menu");
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        _ => {}
    }
}

fn write_tooltip(dst: &mut [u16; 128], text: &str) {
    dst.fill(0);
    let mut idx = 0;
    for unit in text.encode_utf16() {
        if idx >= dst.len() - 1 {
            break;
        }
        dst[idx] = unit;
        idx += 1;
    }
    dst[idx] = 0;
}

fn acquire_single_instance(channel_name: &str) -> io::Result<Option<OwnedHandle>> {
    let sanitized: String = channel_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mutex_name = HSTRING::from(format!("Local\\rdpty_tray_{sanitized}"));

    let handle = unsafe { CreateMutexW(None, false, &mutex_name) }
        .map_err(|e| win_error("CreateMutexW", e))?;
    let last_err = unsafe { GetLastError() };
    let owned = OwnedHandle::new(handle)
        .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "CreateMutexW returned invalid handle"))?;

    if last_err == ERROR_ALREADY_EXISTS {
        return Ok(None);
    }
    Ok(Some(owned))
}

fn create_hicon(size: usize, badge: IconBadge) -> io::Result<HICON> {
    let pixels = render_tray_icon_bgra(size, badge);
    let size_i32 = size as i32;

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size_i32,
            biHeight: -size_i32, // Top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD::default()],
    };

    unsafe {
        let hdc = GetDC(None);
        let mut bits: *mut c_void = ptr::null_mut();
        let hbm_color_res =
            CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        ReleaseDC(None, hdc);

        let hbm_color = hbm_color_res.map_err(|e| win_error("CreateDIBSection", e))?;
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ::from(hbm_color));
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "CreateDIBSection returned null pixel buffer",
            ));
        }

        ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());

        // Monochrome AND mask (all zeros; Windows uses the 32bpp alpha channel).
        let stride = ((size + 15) / 16) * 2;
        let mask_bits = vec![0u8; stride * size];
        let hbm_mask = CreateBitmap(
            size_i32,
            size_i32,
            1,
            1,
            Some(mask_bits.as_ptr() as *const c_void),
        );
        if hbm_mask.is_invalid() {
            let _ = DeleteObject(HGDIOBJ::from(hbm_color));
            return Err(last_os_error("CreateBitmap"));
        }

        let icon_info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon_res = CreateIconIndirect(&icon_info);

        let _ = DeleteObject(HGDIOBJ::from(hbm_color));
        let _ = DeleteObject(HGDIOBJ::from(hbm_mask));

        hicon_res.map_err(|e| win_error("CreateIconIndirect", e))
    }
}
