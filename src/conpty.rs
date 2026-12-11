//! Windows Pseudo Console (ConPTY) wrapper.
//!
//! Spawns a shell attached to a `CreatePseudoConsole` instance and provides:
//! - `ConPtyOutput` (blocking reader for VT100/ANSI output)
//! - `ConPtyControl` (write stdin bytes, resize pseudo console, wait/terminate)

use std::ffi::c_void;
use std::io;
use std::mem::{self, size_of};
use std::ptr;
use std::sync::{Arc, Mutex};

use crate::win32::{
    hresult_error, last_os_error, wait_multiple, ClosePseudoConsole, CreatePipe, CreateProcessW,
    CreatePseudoConsole, DeleteProcThreadAttributeList, GetExitCodeProcess, GetLastError,
    InitializeProcThreadAttributeList, OwnedHandle, ReadFile, ResizePseudoConsole,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject, WriteFile, COORD,
    ERROR_BROKEN_PIPE, ERROR_INSUFFICIENT_BUFFER, EXTENDED_STARTUPINFO_PRESENT, FALSE, HANDLE,
    HPCON, INFINITE, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTUPINFOEXW,
    WAIT_OBJECT_0,
};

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
        let hr = unsafe { ResizePseudoConsole(hpc, coord) };
        if hr < 0 {
            return Err(hresult_error("ResizePseudoConsole", hr));
        }
        Ok(())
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
        let mut read_bytes: u32 = 0;
        let ok = unsafe {
            ReadFile(
                self.pipe_read.raw(),
                buf.as_mut_ptr() as *mut c_void,
                buf.len().min(u32::MAX as usize) as u32,
                &mut read_bytes,
                ptr::null_mut(),
            )
        };
        if ok == FALSE {
            let code = unsafe { GetLastError() };
            if code == ERROR_BROKEN_PIPE {
                return Ok(0);
            }
            return Err(last_os_error("ReadFile(ConPTY output)"));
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
            let mut written: u32 = 0;
            let ok = unsafe {
                WriteFile(
                    pipe.raw(),
                    data.as_ptr() as *const c_void,
                    data.len().min(u32::MAX as usize) as u32,
                    &mut written,
                    ptr::null_mut(),
                )
            };
            if ok == FALSE {
                return Err(last_os_error("WriteFile(ConPTY input)"));
            }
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
        let ok = unsafe { GetExitCodeProcess(self.process.raw(), &mut exit_code) };
        if ok == FALSE {
            return Err(last_os_error("GetExitCodeProcess"));
        }
        Ok(exit_code)
    }

    /// Forcefully terminate the child process (used when the DVC drops).
    pub fn terminate(&self) {
        unsafe {
            TerminateProcess(self.process.raw(), 1);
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
    let mut hpc: HPCON = ptr::null_mut();
    let hr = unsafe {
        CreatePseudoConsole(
            size,
            pty_in_read.raw(),
            pty_out_write.raw(),
            0,
            &mut hpc,
        )
    };
    if hr < 0 {
        return Err(hresult_error("CreatePseudoConsole", hr));
    }

    // Close the ConPTY-side ends immediately in the parent process; ConPTY holds
    // its own duplicates and keeping `pty_out_write` open would prevent EOF.
    drop(pty_in_read);
    drop(pty_out_write);

    let pty = Arc::new(PseudoConsoleHandle::new(hpc));

    // 3. Prepare STARTUPINFOEXW with PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE.
    let mut attr_size: usize = 0;
    let init_probe = unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut attr_size) };
    if init_probe == FALSE {
        let code = unsafe { GetLastError() };
        if code != ERROR_INSUFFICIENT_BUFFER {
            return Err(last_os_error("InitializeProcThreadAttributeList(size)"));
        }
    }

    // Allocate 8-byte-aligned backing storage for the attribute list.
    let attr_words = (attr_size + size_of::<usize>() - 1) / size_of::<usize>();
    let mut attr_storage = vec![0usize; attr_words.max(1)];
    let attr_ptr = attr_storage.as_mut_ptr() as *mut c_void;

    if unsafe { InitializeProcThreadAttributeList(attr_ptr, 1, 0, &mut attr_size) } == FALSE {
        return Err(last_os_error("InitializeProcThreadAttributeList"));
    }

    struct AttrListGuard(*mut c_void);
    impl Drop for AttrListGuard {
        fn drop(&mut self) {
            unsafe {
                DeleteProcThreadAttributeList(self.0);
            }
        }
    }
    let _attr_guard = AttrListGuard(attr_ptr);

    // Note: Per Microsoft's ConPTY spec, lpValue is `hpc` itself (NOT `&hpc`).
    let upd_ok = unsafe {
        UpdateProcThreadAttribute(
            attr_ptr,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
            hpc,
            size_of::<HPCON>(),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if upd_ok == FALSE {
        return Err(last_os_error(
            "UpdateProcThreadAttribute(PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE)",
        ));
    }

    let mut si_ex: STARTUPINFOEXW = unsafe { mem::zeroed() };
    si_ex.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    si_ex.lpAttributeList = attr_ptr;

    // CreateProcessW requires a mutable NUL-terminated UTF-16 command line.
    let mut cmd_utf16: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
    let mut pi: PROCESS_INFORMATION = unsafe { mem::zeroed() };

    // Do NOT set STARTF_USESTDHANDLES or bInheritHandles = TRUE for ConPTY.
    let created = unsafe {
        CreateProcessW(
            ptr::null(),
            cmd_utf16.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            FALSE,
            EXTENDED_STARTUPINFO_PRESENT,
            ptr::null_mut(),
            ptr::null(),
            &si_ex.StartupInfo,
            &mut pi,
        )
    };
    if created == FALSE {
        return Err(last_os_error(&format!("CreateProcessW({command:?})")));
    }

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
    let mut read_h: HANDLE = ptr::null_mut();
    let mut write_h: HANDLE = ptr::null_mut();
    let ok = unsafe { CreatePipe(&mut read_h, &mut write_h, ptr::null(), 0) };
    if ok == FALSE {
        return Err(last_os_error("CreatePipe"));
    }
    let r = OwnedHandle::new(read_h)
        .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "CreatePipe read handle invalid"))?;
    let w = OwnedHandle::new(write_h)
        .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "CreatePipe write handle invalid"))?;
    Ok((r, w))
}
