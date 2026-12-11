//! Minimal, zero-dependency Win32 FFI bindings for RDP Dynamic Virtual Channels
//! (`wtsapi32.dll`), Windows ConPTY (`kernel32.dll`), system tray UI
//! (`user32.dll`, `shell32.dll`, `gdi32.dll`), and per-user autostart
//! (`advapi32.dll`).

#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::ptr;

pub type BOOL = i32;
pub type BYTE = u8;
pub type WORD = u16;
pub type DWORD = u32;
pub type UINT = u32;
pub type LONG = i32;
pub type LSTATUS = i32;
pub type HRESULT = i32;
pub type ATOM = u16;
pub type WPARAM = usize;
pub type LPARAM = isize;
pub type LRESULT = isize;
pub type HANDLE = *mut c_void;
pub type HPCON = *mut c_void;
pub type HWND = *mut c_void;
pub type HINSTANCE = *mut c_void;
pub type HMODULE = *mut c_void;
pub type HICON = *mut c_void;
pub type HCURSOR = *mut c_void;
pub type HBRUSH = *mut c_void;
pub type HMENU = *mut c_void;
pub type HBITMAP = *mut c_void;
pub type HDC = *mut c_void;
pub type HGDIOBJ = *mut c_void;
pub type HKEY = *mut c_void;

pub type WNDPROC =
    Option<unsafe extern "system" fn(HWND, UINT, WPARAM, LPARAM) -> LRESULT>;

pub const FALSE: BOOL = 0;
pub const TRUE: BOOL = 1;

pub const INVALID_HANDLE_VALUE: HANDLE = -1isize as HANDLE;

// WTS / RDP DVC & session constants
pub const WTS_CURRENT_SERVER_HANDLE: HANDLE = ptr::null_mut();
pub const WTS_CURRENT_SESSION: DWORD = 0xFFFF_FFFF;
pub const WTS_CHANNEL_OPTION_DYNAMIC: DWORD = 0x0000_0001;
pub const WTS_VIRTUAL_FILE_HANDLE: DWORD = 1;
pub const WTS_CONNECT_STATE: DWORD = 8;
pub const WTS_CLIENT_PROTOCOL_TYPE: DWORD = 16;
pub const WTS_PROTOCOL_TYPE_RDP: WORD = 2;
pub const WTS_ACTIVE: DWORD = 0;
pub const WTS_DISCONNECTED: DWORD = 4;
pub const NOTIFY_FOR_THIS_SESSION: DWORD = 0;

pub const WM_WTSSESSION_CHANGE: UINT = 0x02B1;
pub const WTS_CONSOLE_CONNECT: WPARAM = 0x1;
pub const WTS_CONSOLE_DISCONNECT: WPARAM = 0x2;
pub const WTS_REMOTE_CONNECT: WPARAM = 0x3;
pub const WTS_REMOTE_DISCONNECT: WPARAM = 0x4;
pub const WTS_SESSION_LOGON: WPARAM = 0x5;
pub const WTS_SESSION_LOGOFF: WPARAM = 0x6;
pub const WTS_SESSION_LOCK: WPARAM = 0x7;
pub const WTS_SESSION_UNLOCK: WPARAM = 0x8;

// Handle / process / overlapped / console constants
pub const DUPLICATE_SAME_ACCESS: DWORD = 0x0000_0002;
pub const INFINITE: DWORD = 0xFFFF_FFFF;
pub const WAIT_OBJECT_0: DWORD = 0;
pub const WAIT_TIMEOUT: DWORD = 258;
pub const WAIT_FAILED: DWORD = 0xFFFF_FFFF;
pub const EXTENDED_STARTUPINFO_PRESENT: DWORD = 0x0008_0000;
pub const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x0002_0016;
pub const ATTACH_PARENT_PROCESS: DWORD = 0xFFFF_FFFF;
pub const STD_OUTPUT_HANDLE: DWORD = (-11i32) as DWORD;
pub const STD_ERROR_HANDLE: DWORD = (-12i32) as DWORD;

// Common Win32 error codes
pub const ERROR_SUCCESS: u32 = 0;
pub const ERROR_FILE_NOT_FOUND: u32 = 2;
pub const ERROR_BROKEN_PIPE: u32 = 109;
pub const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
pub const ERROR_ALREADY_EXISTS: u32 = 183;
pub const ERROR_OPERATION_ABORTED: u32 = 995;
pub const ERROR_IO_PENDING: u32 = 997;

// Window / message / menu / tray constants
pub const WS_OVERLAPPED: DWORD = 0x0000_0000;
pub const GWLP_USERDATA: i32 = -21;

pub const WM_CREATE: UINT = 0x0001;
pub const WM_DESTROY: UINT = 0x0002;
pub const WM_CLOSE: UINT = 0x0010;
pub const WM_QUERYENDSESSION: UINT = 0x0011;
pub const WM_ENDSESSION: UINT = 0x0016;
pub const WM_CONTEXTMENU: UINT = 0x007B;
pub const WM_NCCREATE: UINT = 0x0081;
pub const WM_COMMAND: UINT = 0x0111;
pub const WM_LBUTTONUP: UINT = 0x0202;
pub const WM_LBUTTONDBLCLK: UINT = 0x0203;
pub const WM_RBUTTONUP: UINT = 0x0205;
pub const WM_USER: UINT = 0x0400;

pub const NIM_ADD: DWORD = 0x0000_0000;
pub const NIM_MODIFY: DWORD = 0x0000_0001;
pub const NIM_DELETE: DWORD = 0x0000_0002;

pub const NIF_MESSAGE: UINT = 0x0000_0001;
pub const NIF_ICON: UINT = 0x0000_0002;
pub const NIF_TIP: UINT = 0x0000_0004;

pub const MF_STRING: UINT = 0x0000_0000;
pub const MF_UNCHECKED: UINT = 0x0000_0000;
pub const MF_GRAYED: UINT = 0x0000_0001;
pub const MF_DISABLED: UINT = 0x0000_0002;
pub const MF_CHECKED: UINT = 0x0000_0008;
pub const MF_SEPARATOR: UINT = 0x0000_0800;

pub const TPM_LEFTALIGN: UINT = 0x0000;
pub const TPM_RIGHTBUTTON: UINT = 0x0002;
pub const TPM_BOTTOMALIGN: UINT = 0x0020;

pub const SM_CXSMICON: i32 = 49;
pub const SM_CYSMICON: i32 = 50;
pub const SW_SHOWNORMAL: i32 = 1;

// GDI constants
pub const BI_RGB: DWORD = 0;
pub const DIB_RGB_COLORS: UINT = 0;

// Registry constants (note: HKEY_CURRENT_USER is sign-extended on 64-bit Windows)
pub const HKEY_CURRENT_USER: HKEY = (0x8000_0001_u32 as i32 as isize) as HKEY;
pub const KEY_QUERY_VALUE: DWORD = 0x0001;
pub const KEY_SET_VALUE: DWORD = 0x0002;
pub const KEY_READ: DWORD = 0x0002_0019;
pub const KEY_WRITE: DWORD = 0x0002_0006;
pub const REG_SZ: DWORD = 1;

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct COORD {
    pub X: i16,
    pub Y: i16,
}

#[repr(C)]
pub struct SECURITY_ATTRIBUTES {
    pub nLength: DWORD,
    pub lpSecurityDescriptor: *mut c_void,
    pub bInheritHandle: BOOL,
}

#[repr(C)]
pub struct OVERLAPPED {
    pub Internal: usize,
    pub InternalHigh: usize,
    pub Offset: DWORD,
    pub OffsetHigh: DWORD,
    pub hEvent: HANDLE,
}

#[repr(C)]
pub struct STARTUPINFOW {
    pub cb: DWORD,
    pub lpReserved: *mut u16,
    pub lpDesktop: *mut u16,
    pub lpTitle: *mut u16,
    pub dwX: DWORD,
    pub dwY: DWORD,
    pub dwXSize: DWORD,
    pub dwYSize: DWORD,
    pub dwXCountChars: DWORD,
    pub dwYCountChars: DWORD,
    pub dwFillAttribute: DWORD,
    pub dwFlags: DWORD,
    pub wShowWindow: WORD,
    pub cbReserved2: WORD,
    pub lpReserved2: *mut u8,
    pub hStdInput: HANDLE,
    pub hStdOutput: HANDLE,
    pub hStdError: HANDLE,
}

#[repr(C)]
pub struct STARTUPINFOEXW {
    pub StartupInfo: STARTUPINFOW,
    pub lpAttributeList: *mut c_void,
}

#[repr(C)]
pub struct PROCESS_INFORMATION {
    pub hProcess: HANDLE,
    pub hThread: HANDLE,
    pub dwProcessId: DWORD,
    pub dwThreadId: DWORD,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct POINT {
    pub x: LONG,
    pub y: LONG,
}

#[repr(C)]
pub struct MSG {
    pub hwnd: HWND,
    pub message: UINT,
    pub wParam: WPARAM,
    pub lParam: LPARAM,
    pub time: DWORD,
    pub pt: POINT,
}

#[repr(C)]
pub struct WNDCLASSEXW {
    pub cbSize: UINT,
    pub style: UINT,
    pub lpfnWndProc: WNDPROC,
    pub cbClsExtra: i32,
    pub cbWndExtra: i32,
    pub hInstance: HINSTANCE,
    pub hIcon: HICON,
    pub hCursor: HCURSOR,
    pub hbrBackground: HBRUSH,
    pub lpszMenuName: *const u16,
    pub lpszClassName: *const u16,
    pub hIconSm: HICON,
}

#[repr(C)]
pub struct CREATESTRUCTW {
    pub lpCreateParams: *mut c_void,
    pub hInstance: HINSTANCE,
    pub hMenu: HMENU,
    pub hwndParent: HWND,
    pub cy: i32,
    pub cx: i32,
    pub y: i32,
    pub x: i32,
    pub style: LONG,
    pub lpszName: *const u16,
    pub lpszClass: *const u16,
    pub dwExStyle: DWORD,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct GUID {
    pub Data1: u32,
    pub Data2: u16,
    pub Data3: u16,
    pub Data4: [u8; 8],
}

#[repr(C)]
pub struct NOTIFYICONDATAW {
    pub cbSize: DWORD,
    pub hWnd: HWND,
    pub uID: UINT,
    pub uFlags: UINT,
    pub uCallbackMessage: UINT,
    pub hIcon: HICON,
    pub szTip: [u16; 128],
    pub dwState: DWORD,
    pub dwStateMask: DWORD,
    pub szInfo: [u16; 256],
    pub uTimeoutOrVersion: UINT,
    pub szInfoTitle: [u16; 64],
    pub dwInfoFlags: DWORD,
    pub guidItem: GUID,
    pub hBalloonIcon: HICON,
}

#[repr(C)]
pub struct BITMAPINFOHEADER {
    pub biSize: DWORD,
    pub biWidth: LONG,
    pub biHeight: LONG,
    pub biPlanes: WORD,
    pub biBitCount: WORD,
    pub biCompression: DWORD,
    pub biSizeImage: DWORD,
    pub biXPelsPerMeter: LONG,
    pub biYPelsPerMeter: LONG,
    pub biClrUsed: DWORD,
    pub biClrImportant: DWORD,
}

#[repr(C)]
pub struct RGBQUAD {
    pub rgbBlue: BYTE,
    pub rgbGreen: BYTE,
    pub rgbRed: BYTE,
    pub rgbReserved: BYTE,
}

#[repr(C)]
pub struct BITMAPINFO {
    pub bmiHeader: BITMAPINFOHEADER,
    pub bmiColors: [RGBQUAD; 1],
}

#[repr(C)]
pub struct ICONINFO {
    pub fIcon: BOOL,
    pub xHotspot: DWORD,
    pub yHotspot: DWORD,
    pub hbmMask: HBITMAP,
    pub hbmColor: HBITMAP,
}

// Compile-time ABI sanity checks for 64-bit Windows
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<NOTIFYICONDATAW>() == 976);
    assert!(size_of::<WNDCLASSEXW>() == 80);
    assert!(size_of::<MSG>() == 48);
    assert!(size_of::<BITMAPINFOHEADER>() == 40);
    assert!(size_of::<ICONINFO>() == 32);
};

#[link(name = "wtsapi32")]
extern "system" {
    pub fn WTSVirtualChannelOpenEx(
        SessionId: DWORD,
        pVirtualName: *mut i8,
        flags: DWORD,
    ) -> HANDLE;

    pub fn WTSVirtualChannelQuery(
        hChannelHandle: HANDLE,
        WtsVirtualClass: DWORD,
        ppBuffer: *mut *mut c_void,
        pBytesReturned: *mut DWORD,
    ) -> BOOL;

    pub fn WTSFreeMemory(pMemory: *mut c_void);

    pub fn WTSVirtualChannelClose(hChannelHandle: HANDLE) -> BOOL;

    pub fn WTSRegisterSessionNotification(hWnd: HWND, dwFlags: DWORD) -> BOOL;
    pub fn WTSUnRegisterSessionNotification(hWnd: HWND) -> BOOL;

    pub fn WTSQuerySessionInformationW(
        hServer: HANDLE,
        SessionId: DWORD,
        WTSInfoClass: DWORD,
        ppBuffer: *mut *mut u16,
        pBytesReturned: *mut DWORD,
    ) -> BOOL;
}

#[link(name = "kernel32")]
extern "system" {
    pub fn GetLastError() -> DWORD;
    pub fn GetCurrentProcess() -> HANDLE;
    pub fn GetModuleHandleW(lpModuleName: *const u16) -> HMODULE;
    pub fn CloseHandle(hObject: HANDLE) -> BOOL;

    pub fn AttachConsole(dwProcessId: DWORD) -> BOOL;
    pub fn GetStdHandle(nStdHandle: DWORD) -> HANDLE;

    pub fn CreateMutexW(
        lpMutexAttributes: *const SECURITY_ATTRIBUTES,
        bInitialOwner: BOOL,
        lpName: *const u16,
    ) -> HANDLE;

    pub fn DuplicateHandle(
        hSourceProcessHandle: HANDLE,
        hSourceHandle: HANDLE,
        hTargetProcessHandle: HANDLE,
        lpTargetHandle: *mut HANDLE,
        dwDesiredAccess: DWORD,
        bInheritHandle: BOOL,
        dwOptions: DWORD,
    ) -> BOOL;

    pub fn CreatePipe(
        hReadPipe: *mut HANDLE,
        hWritePipe: *mut HANDLE,
        lpPipeAttributes: *const SECURITY_ATTRIBUTES,
        nSize: DWORD,
    ) -> BOOL;

    pub fn ReadFile(
        hFile: HANDLE,
        lpBuffer: *mut c_void,
        nNumberOfBytesToRead: DWORD,
        lpNumberOfBytesRead: *mut DWORD,
        lpOverlapped: *mut OVERLAPPED,
    ) -> BOOL;

    pub fn WriteFile(
        hFile: HANDLE,
        lpBuffer: *const c_void,
        nNumberOfBytesToWrite: DWORD,
        lpNumberOfBytesWritten: *mut DWORD,
        lpOverlapped: *mut OVERLAPPED,
    ) -> BOOL;

    pub fn CreateEventW(
        lpEventAttributes: *const SECURITY_ATTRIBUTES,
        bManualReset: BOOL,
        bInitialState: BOOL,
        lpName: *const u16,
    ) -> HANDLE;

    pub fn SetEvent(hEvent: HANDLE) -> BOOL;
    pub fn ResetEvent(hEvent: HANDLE) -> BOOL;

    pub fn GetOverlappedResult(
        hFile: HANDLE,
        lpOverlapped: *mut OVERLAPPED,
        lpNumberOfBytesTransferred: *mut DWORD,
        bWait: BOOL,
    ) -> BOOL;

    pub fn CancelIoEx(hFile: HANDLE, lpOverlapped: *const OVERLAPPED) -> BOOL;

    pub fn WaitForSingleObject(hHandle: HANDLE, dwMilliseconds: DWORD) -> DWORD;
    pub fn WaitForMultipleObjects(
        nCount: DWORD,
        lpHandles: *const HANDLE,
        bWaitAll: BOOL,
        dwMilliseconds: DWORD,
    ) -> DWORD;
    pub fn GetExitCodeProcess(hProcess: HANDLE, lpExitCode: *mut DWORD) -> BOOL;
    pub fn TerminateProcess(hProcess: HANDLE, uExitCode: u32) -> BOOL;

    pub fn CreatePseudoConsole(
        size: COORD,
        hInput: HANDLE,
        hOutput: HANDLE,
        dwFlags: DWORD,
        phPC: *mut HPCON,
    ) -> HRESULT;

    pub fn ResizePseudoConsole(hPC: HPCON, size: COORD) -> HRESULT;
    pub fn ClosePseudoConsole(hPC: HPCON);

    pub fn InitializeProcThreadAttributeList(
        lpAttributeList: *mut c_void,
        dwAttributeCount: DWORD,
        dwFlags: DWORD,
        lpSize: *mut usize,
    ) -> BOOL;

    pub fn UpdateProcThreadAttribute(
        lpAttributeList: *mut c_void,
        dwFlags: DWORD,
        Attribute: usize,
        lpValue: *mut c_void,
        cbSize: usize,
        lpPreviousValue: *mut c_void,
        lpReturnSize: *mut usize,
    ) -> BOOL;

    pub fn DeleteProcThreadAttributeList(lpAttributeList: *mut c_void);

    pub fn CreateProcessW(
        lpApplicationName: *const u16,
        lpCommandLine: *mut u16,
        lpProcessAttributes: *const SECURITY_ATTRIBUTES,
        lpThreadAttributes: *const SECURITY_ATTRIBUTES,
        bInheritHandles: BOOL,
        dwCreationFlags: DWORD,
        lpEnvironment: *mut c_void,
        lpCurrentDirectory: *const u16,
        lpStartupInfo: *const STARTUPINFOW,
        lpProcessInformation: *mut PROCESS_INFORMATION,
    ) -> BOOL;
}

#[link(name = "user32")]
extern "system" {
    pub fn RegisterClassExW(lpwcx: *const WNDCLASSEXW) -> ATOM;
    pub fn UnregisterClassW(lpClassName: *const u16, hInstance: HINSTANCE) -> BOOL;

    pub fn CreateWindowExW(
        dwExStyle: DWORD,
        lpClassName: *const u16,
        lpWindowName: *const u16,
        dwStyle: DWORD,
        X: i32,
        Y: i32,
        nWidth: i32,
        nHeight: i32,
        hWndParent: HWND,
        hMenu: HMENU,
        hInstance: HINSTANCE,
        lpParam: *mut c_void,
    ) -> HWND;

    pub fn FindWindowW(lpClassName: *const u16, lpWindowName: *const u16) -> HWND;
    pub fn DestroyWindow(hWnd: HWND) -> BOOL;
    pub fn DefWindowProcW(hWnd: HWND, Msg: UINT, wParam: WPARAM, lParam: LPARAM) -> LRESULT;

    pub fn GetMessageW(
        lpMsg: *mut MSG,
        hWnd: HWND,
        wMsgFilterMin: UINT,
        wMsgFilterMax: UINT,
    ) -> BOOL;
    pub fn TranslateMessage(lpMsg: *const MSG) -> BOOL;
    pub fn DispatchMessageW(lpMsg: *const MSG) -> LRESULT;
    pub fn PostMessageW(hWnd: HWND, Msg: UINT, wParam: WPARAM, lParam: LPARAM) -> BOOL;
    pub fn PostQuitMessage(nExitCode: i32);
    pub fn RegisterWindowMessageW(lpString: *const u16) -> UINT;

    pub fn SetWindowLongPtrW(hWnd: HWND, nIndex: i32, dwNewLong: isize) -> isize;
    pub fn GetWindowLongPtrW(hWnd: HWND, nIndex: i32) -> isize;

    pub fn CreatePopupMenu() -> HMENU;
    pub fn AppendMenuW(
        hMenu: HMENU,
        uFlags: UINT,
        uIDNewItem: usize,
        lpNewItem: *const u16,
    ) -> BOOL;
    pub fn TrackPopupMenu(
        hMenu: HMENU,
        uFlags: UINT,
        x: i32,
        y: i32,
        nReserved: i32,
        hWnd: HWND,
        prcRect: *const c_void,
    ) -> BOOL;
    pub fn DestroyMenu(hMenu: HMENU) -> BOOL;
    pub fn SetForegroundWindow(hWnd: HWND) -> BOOL;
    pub fn GetCursorPos(lpPoint: *mut POINT) -> BOOL;

    pub fn GetDC(hWnd: HWND) -> HDC;
    pub fn ReleaseDC(hWnd: HWND, hDC: HDC) -> i32;
    pub fn GetSystemMetrics(nIndex: i32) -> i32;
    pub fn CreateIconIndirect(piconinfo: *const ICONINFO) -> HICON;
    pub fn DestroyIcon(hIcon: HICON) -> BOOL;
}

#[link(name = "gdi32")]
extern "system" {
    pub fn CreateDIBSection(
        hdc: HDC,
        pbmi: *const BITMAPINFO,
        usage: UINT,
        ppvBits: *mut *mut c_void,
        hSection: HANDLE,
        offset: DWORD,
    ) -> HBITMAP;

    pub fn CreateBitmap(
        nWidth: i32,
        nHeight: i32,
        nPlanes: UINT,
        nBitCount: UINT,
        lpBits: *const c_void,
    ) -> HBITMAP;

    pub fn DeleteObject(ho: HGDIOBJ) -> BOOL;
}

#[link(name = "shell32")]
extern "system" {
    pub fn Shell_NotifyIconW(dwMessage: DWORD, lpData: *const NOTIFYICONDATAW) -> BOOL;

    pub fn ShellExecuteW(
        hwnd: HWND,
        lpOperation: *const u16,
        lpFile: *const u16,
        lpParameters: *const u16,
        lpDirectory: *const u16,
        nShowCmd: i32,
    ) -> HINSTANCE;
}

#[link(name = "advapi32")]
extern "system" {
    pub fn RegOpenKeyExW(
        hKey: HKEY,
        lpSubKey: *const u16,
        ulOptions: DWORD,
        samDesired: DWORD,
        phkResult: *mut HKEY,
    ) -> LSTATUS;

    pub fn RegCreateKeyExW(
        hKey: HKEY,
        lpSubKey: *const u16,
        Reserved: DWORD,
        lpClass: *mut u16,
        dwOptions: DWORD,
        samDesired: DWORD,
        lpSecurityAttributes: *const SECURITY_ATTRIBUTES,
        phkResult: *mut HKEY,
        lpdwDisposition: *mut DWORD,
    ) -> LSTATUS;

    pub fn RegQueryValueExW(
        hKey: HKEY,
        lpValueName: *const u16,
        lpReserved: *mut DWORD,
        lpType: *mut DWORD,
        lpData: *mut BYTE,
        lpcbData: *mut DWORD,
    ) -> LSTATUS;

    pub fn RegSetValueExW(
        hKey: HKEY,
        lpValueName: *const u16,
        Reserved: DWORD,
        dwType: DWORD,
        lpData: *const BYTE,
        cbData: DWORD,
    ) -> LSTATUS;

    pub fn RegDeleteValueW(hKey: HKEY, lpValueName: *const u16) -> LSTATUS;

    pub fn RegCloseKey(hKey: HKEY) -> LSTATUS;
}

/// Encode a Rust `&str` as a NUL-terminated UTF-16 buffer for Win32 `W` APIs.
pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Convert the thread's last Win32 error into a contextual `io::Error`.
pub fn last_os_error(context: &str) -> io::Error {
    let err = io::Error::last_os_error();
    io::Error::new(err.kind(), format!("{context}: {err}"))
}

/// Convert a failing `HRESULT` into a contextual `io::Error`.
pub fn hresult_error(context: &str, hr: HRESULT) -> io::Error {
    io::Error::new(
        io::ErrorKind::Other,
        format!("{context}: HRESULT 0x{:08x}", hr as u32),
    )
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
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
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
            CloseHandle(self.0);
        }
    }
}

/// Create a Win32 event (`manual_reset = true` for manual-reset, `false` for auto-reset).
pub fn create_event(manual_reset: bool) -> io::Result<OwnedHandle> {
    let h = unsafe {
        CreateEventW(
            ptr::null(),
            if manual_reset { TRUE } else { FALSE },
            FALSE,
            ptr::null(),
        )
    };
    OwnedHandle::new(h).ok_or_else(|| last_os_error("CreateEventW"))
}

/// Create a manual-reset, initially unsignaled Win32 event for `OVERLAPPED` I/O.
pub fn create_overlapped_event() -> io::Result<OwnedHandle> {
    create_event(true)
}

/// Signal a Win32 event handle.
pub fn set_event(event: &OwnedHandle) {
    unsafe {
        SetEvent(event.raw());
    }
}

/// Wait on one or more handles until one signals or `timeout_ms` elapses.
/// Returns `Ok(Some(index))` if handle `index` signaled, or `Ok(None)` on timeout.
pub fn wait_multiple(handles: &[HANDLE], timeout_ms: DWORD) -> io::Result<Option<usize>> {
    if handles.is_empty() {
        return Ok(None);
    }
    let res = unsafe {
        WaitForMultipleObjects(handles.len() as DWORD, handles.as_ptr(), FALSE, timeout_ms)
    };
    if res == WAIT_TIMEOUT {
        Ok(None)
    } else if res == WAIT_FAILED {
        Err(last_os_error("WaitForMultipleObjects"))
    } else if res >= WAIT_OBJECT_0 && (res - WAIT_OBJECT_0) < handles.len() as DWORD {
        Ok(Some((res - WAIT_OBJECT_0) as usize))
    } else {
        Err(io::Error::new(
            io::ErrorKind::Other,
            format!("WaitForMultipleObjects returned unexpected code {res}"),
        ))
    }
}

/// Attach to the parent console (PowerShell / cmd.exe) when running a
/// `windows_subsystem = "windows"` binary in CLI mode, without clobbering
/// redirected stdout/stderr pipes.
pub fn attach_parent_console_if_needed() {
    unsafe {
        let out_h = GetStdHandle(STD_OUTPUT_HANDLE);
        let err_h = GetStdHandle(STD_ERROR_HANDLE);
        let has_out = !out_h.is_null() && out_h != INVALID_HANDLE_VALUE;
        let has_err = !err_h.is_null() && err_h != INVALID_HANDLE_VALUE;
        if !has_out && !has_err {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// Returns `true` when the current Windows session is an active (non-disconnected)
/// Remote Desktop (RDP) session.
pub fn is_active_rdp_session() -> bool {
    let proto = query_wts_u16(WTS_CLIENT_PROTOCOL_TYPE);
    if proto != Some(WTS_PROTOCOL_TYPE_RDP) {
        return false;
    }
    match query_wts_u32(WTS_CONNECT_STATE) {
        Some(WTS_DISCONNECTED) => false,
        Some(_) => true,
        None => true,
    }
}

fn query_wts_u16(info_class: DWORD) -> Option<u16> {
    let mut buf: *mut u16 = ptr::null_mut();
    let mut bytes: DWORD = 0;
    let ok = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            info_class,
            &mut buf,
            &mut bytes,
        )
    };
    if ok == FALSE || buf.is_null() {
        return None;
    }
    let val = if (bytes as usize) >= size_of::<u16>() {
        Some(unsafe { *buf })
    } else {
        None
    };
    unsafe {
        WTSFreeMemory(buf as *mut c_void);
    }
    val
}

fn query_wts_u32(info_class: DWORD) -> Option<u32> {
    let mut buf: *mut u16 = ptr::null_mut();
    let mut bytes: DWORD = 0;
    let ok = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            info_class,
            &mut buf,
            &mut bytes,
        )
    };
    if ok == FALSE || buf.is_null() {
        return None;
    }
    let val = if (bytes as usize) >= size_of::<u32>() {
        Some(unsafe { *(buf as *const u32) })
    } else {
        None
    };
    unsafe {
        WTSFreeMemory(buf as *mut c_void);
    }
    val
}
