//! Small ergonomic Win32 helpers built on the official `windows` crate
//! (`windows-rs`).

use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::ptr;

use windows::core::{Error as WinError, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Console::{
    AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
};
use windows::Win32::System::RemoteDesktop::{
    WTSClientProtocolType, WTSConnectState, WTSDisconnected, WTSFreeMemory,
    WTSQuerySessionInformationW, WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION,
    WTS_PROTOCOL_TYPE_RDP, WTS_INFO_CLASS,
};
use windows::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects,
};

/// Encode a Rust `&str` as a NUL-terminated UTF-16 buffer for Win32 `W` APIs.
pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Convert a `windows::core::Error` into a contextual `io::Error`.
pub fn win_error(context: &str, err: WinError) -> io::Error {
    let io_err: io::Error = err.into();
    io::Error::new(io_err.kind(), format!("{context}: {io_err}"))
}

/// Convert the thread's last Win32 error into a contextual `io::Error`.
pub fn last_os_error(context: &str) -> io::Error {
    let err = io::Error::last_os_error();
    io::Error::new(err.kind(), format!("{context}: {err}"))
}

/// Owned Win32 `HANDLE` that closes itself on drop.
#[derive(Debug)]
pub struct OwnedHandle(HANDLE);

// Win32 kernel handles (files, pipes, events, processes, mutexes) are
// process-wide and safe to move/share across threads when synchronized.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    pub fn new(raw: HANDLE) -> Option<Self> {
        if raw.is_invalid() {
            None
        } else {
            Some(Self(raw))
        }
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Create a Win32 event (`manual_reset = true` for manual-reset, `false` for auto-reset).
pub fn create_event(manual_reset: bool) -> io::Result<OwnedHandle> {
    let h = unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null()) }
        .map_err(|e| win_error("CreateEventW", e))?;
    OwnedHandle::new(h)
        .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "CreateEventW returned invalid handle"))
}

/// Create a manual-reset, initially unsignaled Win32 event for `OVERLAPPED` I/O.
pub fn create_overlapped_event() -> io::Result<OwnedHandle> {
    create_event(true)
}

/// Signal a Win32 event handle.
pub fn set_event(event: &OwnedHandle) {
    unsafe {
        let _ = SetEvent(event.raw());
    }
}

/// Reset a manual-reset Win32 event handle to the nonsignaled state.
pub fn reset_event(event: &OwnedHandle) {
    unsafe {
        let _ = ResetEvent(event.raw());
    }
}

/// Wait on one or more handles until one signals or `timeout_ms` elapses.
/// Returns `Ok(Some(index))` if handle `index` signaled, or `Ok(None)` on timeout.
pub fn wait_multiple(handles: &[HANDLE], timeout_ms: u32) -> io::Result<Option<usize>> {
    if handles.is_empty() {
        return Ok(None);
    }
    let res = unsafe { WaitForMultipleObjects(handles, false, timeout_ms) };
    if res == WAIT_TIMEOUT {
        Ok(None)
    } else if res == WAIT_FAILED {
        Err(last_os_error("WaitForMultipleObjects"))
    } else if let Some(idx) = res.0.checked_sub(WAIT_OBJECT_0.0) {
        if (idx as usize) < handles.len() {
            Ok(Some(idx as usize))
        } else {
            Err(io::Error::other(format!(
                "WaitForMultipleObjects returned unexpected code {}",
                res.0
            )))
        }
    } else {
        Err(io::Error::other(format!(
            "WaitForMultipleObjects returned unexpected code {}",
            res.0
        )))
    }
}

/// Attach to the parent console (PowerShell / cmd.exe) when running a
/// `windows_subsystem = "windows"` binary in CLI mode, without clobbering
/// redirected stdout/stderr pipes.
pub fn attach_parent_console_if_needed() {
    unsafe {
        let has_out = GetStdHandle(STD_OUTPUT_HANDLE).is_ok_and(|h| !h.is_invalid());
        let has_err = GetStdHandle(STD_ERROR_HANDLE).is_ok_and(|h| !h.is_invalid());
        if !has_out && !has_err {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// Returns `true` when the current Windows session is an active (non-disconnected)
/// Remote Desktop (RDP) session.
pub fn is_active_rdp_session() -> bool {
    let proto = query_wts_u16(WTSClientProtocolType);
    if proto != Some(WTS_PROTOCOL_TYPE_RDP as u16) {
        return false;
    }
    match query_wts_u32(WTSConnectState) {
        Some(state) if state == WTSDisconnected.0 as u32 => false,
        Some(_) | None => true,
    }
}

fn query_wts_u16(info_class: WTS_INFO_CLASS) -> Option<u16> {
    let mut buf = PWSTR(ptr::null_mut());
    let mut bytes: u32 = 0;
    let res = unsafe {
        WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            WTS_CURRENT_SESSION,
            info_class,
            &mut buf,
            &mut bytes,
        )
    };
    if res.is_err() || buf.is_null() {
        return None;
    }
    let val = if (bytes as usize) >= size_of::<u16>() {
        Some(unsafe { *buf.0 })
    } else {
        None
    };
    unsafe {
        WTSFreeMemory(buf.0 as *mut c_void);
    }
    val
}

fn query_wts_u32(info_class: WTS_INFO_CLASS) -> Option<u32> {
    let mut buf = PWSTR(ptr::null_mut());
    let mut bytes: u32 = 0;
    let res = unsafe {
        WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            WTS_CURRENT_SESSION,
            info_class,
            &mut buf,
            &mut bytes,
        )
    };
    if res.is_err() || buf.is_null() {
        return None;
    }
    let val = if (bytes as usize) >= size_of::<u32>() {
        Some(unsafe { *(buf.0 as *const u32) })
    } else {
        None
    };
    unsafe {
        WTSFreeMemory(buf.0 as *mut c_void);
    }
    val
}
