//! Windows Pseudo Console (ConPTY) wrapper.
//!
//! Spawns a shell attached to a `CreatePseudoConsole` instance and provides:
//! - `ConPtyOutput` (blocking reader for VT100/ANSI output)
//! - `ConPtyControl` (write stdin bytes, resize pseudo console, wait/terminate)

use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::sync::{Arc, Mutex};

use windows::core::{PCWSTR, PWSTR, WIN32_ERROR};
use windows::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_INSUFFICIENT_BUFFER, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows::Win32::System::Console::{
    ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, COORD, HPCON,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTUPINFOEXW,
};

use crate::win32::{last_os_error, to_wide_null, wait_multiple, win_error, OwnedHandle};

struct PseudoConsoleHandle {
    hpc: Mutex<Option<HPCON>>,
}

unsafe impl Send for PseudoConsoleHandle {}
unsafe impl Sync for PseudoConsoleHandle {}

impl PseudoConsoleHandle {
    fn new(hpc: HPCON) -> Self {
        Self {
            hpc: Mutex::new(Some(hpc)),
        }
    }

    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let guard = self
            .hpc
            .lock()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "ConPTY lock poisoned"))?;
        let Some(hpc) = *guard else {
            return Ok(());
        };
        let coord = COORD {
            X: cols.clamp(1, i16::MAX as u16) as i16,
            Y: rows.clamp(1, i16::MAX as u16) as i16,
        };
        unsafe { ResizePseudoConsole(hpc, coord) }
            .map_err(|e| win_error("ResizePseudoConsole", e))
    }

    /// Explicitly close the pseudo console. This causes `conhost.exe` to flush
    /// and close its write end of the output pipe, unblocking `ConPtyOutput::read`.
    fn close(&self) {
        if let Ok(mut guard) = self.hpc.lock() {
            if let Some(hpc) = guard.take() {
                unsafe {
                    ClosePseudoConsole(hpc);
                }
            }
        }
    }
}

impl Drop for PseudoConsoleHandle {
    fn drop(&mut self) {
        self.close();
    }
}

/// Blocking reader for VT100/ANSI output emitted by ConPTY.
pub struct ConPtyOutput {
    pipe_read: OwnedHandle,
}

impl ConPtyOutput {
    /// Read up to `buf.len()` bytes from the ConPTY output pipe.
    /// Returns `Ok(0)` on EOF (`ERROR_BROKEN_PIPE`).
    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let cap = buf.len().min(u32::MAX as usize);
        let mut read_bytes: u32 = 0;
        let res = unsafe {
            ReadFile(
                self.pipe_read.raw(),
                Some(&mut buf[..cap]),
                Some(&mut read_bytes),
                None,
            )
        };
        if let Err(e) = res {
            if WIN32_ERROR::from_error(&e) == Some(ERROR_BROKEN_PIPE) {
                return Ok(0);
            }
            return Err(win_error("ReadFile(ConPTY output)", e));
        }
        Ok(read_bytes as usize)
    }
}

/// Control handle for writing stdin, resizing ConPTY, and managing the child process.
#[derive(Clone)]
pub struct ConPtyControl {
    pty: Arc<PseudoConsoleHandle>,
    pipe_write: Arc<Mutex<OwnedHandle>>,
    process: Arc<OwnedHandle>,
    pid: u32,
}

impl ConPtyControl {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Write raw terminal input bytes into ConPTY.
    pub fn write_input(&self, mut data: &[u8]) -> io::Result<()> {
        let pipe = self
            .pipe_write
            .lock()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "ConPTY input lock poisoned"))?;
        while !data.is_empty() {
            let chunk_len = data.len().min(u32::MAX as usize);
            let mut written: u32 = 0;
            unsafe {
                WriteFile(
                    pipe.raw(),
                    Some(&data[..chunk_len]),
                    Some(&mut written),
                    None,
                )
            }
            .map_err(|e| win_error("WriteFile(ConPTY input)", e))?;
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "WriteFile(ConPTY input) wrote 0 bytes",
                ));
            }
            data = &data[written as usize..];
        }
        Ok(())
    }

    /// Resize the pseudo console viewport.
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.pty.resize(cols, rows)
    }

    /// Block until the child process exits and return its exit code.
    pub fn wait_exit(&self) -> io::Result<u32> {
        let res = unsafe { WaitForSingleObject(self.process.raw(), INFINITE) };
        if res != WAIT_OBJECT_0 {
            return Err(last_os_error("WaitForSingleObject(child process)"));
        }
        self.exit_code()
    }

    /// Block until either the child process exits or `cancel_event` is signaled.
    ///
    /// Returns `Ok(Some(exit_code))` if the child exited naturally, or `Ok(None)`
    /// if cancelled (after terminating the child process).
    pub fn wait_exit_or_cancel(&self, cancel_event: HANDLE) -> io::Result<Option<u32>> {
        let handles = [self.process.raw(), cancel_event];
        match wait_multiple(&handles, INFINITE)? {
            Some(0) => Ok(Some(self.exit_code()?)),
            Some(1) => {
                self.terminate();
                // Wait briefly for the process handle to finish tearing down.
                unsafe {
                    WaitForSingleObject(self.process.raw(), 2000);
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    fn exit_code(&self) -> io::Result<u32> {
        let mut exit_code: u32 = 0;
        unsafe { GetExitCodeProcess(self.process.raw(), &mut exit_code) }
            .map_err(|e| win_error("GetExitCodeProcess", e))?;
        Ok(exit_code)
    }

    /// Forcefully terminate the child process (used when the DVC drops).
    pub fn terminate(&self) {
        unsafe {
            let _ = TerminateProcess(self.process.raw(), 1);
        }
    }

    /// Close the pseudo console so the ConPTY output pipe reaches EOF cleanly.
    pub fn close_pty(&self) {
        self.pty.close();
    }
}

/// Spawn `command` attached to a fresh ConPTY with dimensions `(cols, rows)`.
pub fn spawn_conpty(command: &str, cols: u16, rows: u16) -> io::Result<(ConPtyControl, ConPtyOutput)> {
    // 1. Create stdin and stdout anonymous pipes for ConPTY.
    let (pty_in_read, parent_in_write) = create_pipe()?;
    let (parent_out_read, pty_out_write) = create_pipe()?;

    // 2. Create the Pseudo Console.
    let size = COORD {
        X: cols.clamp(1, i16::MAX as u16) as i16,
        Y: rows.clamp(1, i16::MAX as u16) as i16,
    };
    let hpc = unsafe { CreatePseudoConsole(size, pty_in_read.raw(), pty_out_write.raw(), 0) }
        .map_err(|e| win_error("CreatePseudoConsole", e))?;

    // Close the ConPTY-side ends immediately in the parent process; ConPTY holds
    // its own duplicates and keeping `pty_out_write` open would prevent EOF.
    drop(pty_in_read);
    drop(pty_out_write);

    let pty = Arc::new(PseudoConsoleHandle::new(hpc));

    // 3. Prepare STARTUPINFOEXW with PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE.
    let mut attr_size: usize = 0;
    if let Err(e) = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut attr_size) } {
        if WIN32_ERROR::from_error(&e) != Some(ERROR_INSUFFICIENT_BUFFER) {
            return Err(win_error("InitializeProcThreadAttributeList(size)", e));
        }
    }

    // Allocate pointer-aligned backing storage for the attribute list.
    let attr_words = (attr_size + size_of::<usize>() - 1) / size_of::<usize>();
    let mut attr_storage = vec![0usize; attr_words.max(1)];
    let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_storage.as_mut_ptr() as *mut c_void);

    unsafe { InitializeProcThreadAttributeList(Some(attr_list), 1, None, &mut attr_size) }
        .map_err(|e| win_error("InitializeProcThreadAttributeList", e))?;

    struct AttrListGuard(LPPROC_THREAD_ATTRIBUTE_LIST);
    impl Drop for AttrListGuard {
        fn drop(&mut self) {
            unsafe {
                DeleteProcThreadAttributeList(self.0);
            }
        }
    }
    let _attr_guard = AttrListGuard(attr_list);

    // Note: Per Microsoft's ConPTY spec, lpValue is `hpc` itself (NOT `&hpc`).
    unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            Some(hpc.0 as *const c_void),
            size_of::<HPCON>(),
            None,
            None,
        )
    }
    .map_err(|e| {
        win_error(
            "UpdateProcThreadAttribute(PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE)",
            e,
        )
    })?;

    let mut si_ex = STARTUPINFOEXW::default();
    si_ex.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    si_ex.lpAttributeList = attr_list;

    // CreateProcessW requires a mutable NUL-terminated UTF-16 command line.
    let mut cmd_utf16 = to_wide_null(command);
    let mut pi = PROCESS_INFORMATION::default();

    // Do NOT set STARTF_USESTDHANDLES or bInheritHandles = true for ConPTY.
    unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmd_utf16.as_mut_ptr())),
            None,
            None,
            false,
            EXTENDED_STARTUPINFO_PRESENT,
            None,
            PCWSTR::null(),
            &si_ex.StartupInfo,
            &mut pi,
        )
    }
    .map_err(|e| win_error(&format!("CreateProcessW({command:?})"), e))?;

    // Close the main thread handle immediately; we only track the process handle.
    let _thread_handle = OwnedHandle::new(pi.hThread);
    let process = OwnedHandle::new(pi.hProcess)
        .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "CreateProcessW returned null handle"))?;

    let control = ConPtyControl {
        pty,
        pipe_write: Arc::new(Mutex::new(parent_in_write)),
        process: Arc::new(process),
        pid: pi.dwProcessId,
    };
    let output = ConPtyOutput {
        pipe_read: parent_out_read,
    };

    Ok((control, output))
}

fn create_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut read_h = HANDLE::default();
    let mut write_h = HANDLE::default();
    unsafe { CreatePipe(&mut read_h, &mut write_h, None, 0) }
        .map_err(|e| win_error("CreatePipe", e))?;
    let r = OwnedHandle::new(read_h)
        .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "CreatePipe read handle invalid"))?;
    let w = OwnedHandle::new(write_h)
        .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "CreatePipe write handle invalid"))?;
    Ok((r, w))
}
