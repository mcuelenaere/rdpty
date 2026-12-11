//! Full-duplex RDP Dynamic Virtual Channel (DVC) transport using
//! `WTSVirtualChannelOpenEx` + `WTSVirtualFileHandle` overlapped I/O.
//!
//! Using the underlying file handle with `OVERLAPPED` `ReadFile` / `WriteFile`
//! avoids the classic Win32 `WTSVirtualChannelRead`/`Write` single-thread
//! serialization deadlock when reading and writing concurrently.

use std::ffi::{c_void, CString};
use std::fmt;
use std::io;
use std::mem::{self, size_of};
use std::ptr;
use std::sync::{Arc, Mutex};

use crate::protocol::{PduReassembler, CHANNEL_PDU_HEADER_LEN};
use crate::win32::{
    create_overlapped_event, last_os_error, CancelIoEx, DuplicateHandle, GetCurrentProcess,
    GetLastError, GetOverlappedResult, OwnedHandle, ReadFile, ResetEvent, WTSFreeMemory,
    WTSVirtualChannelClose, WTSVirtualChannelOpenEx, WTSVirtualChannelQuery, WriteFile,
    DUPLICATE_SAME_ACCESS, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, FALSE,
    HANDLE, OVERLAPPED, TRUE, WTS_CHANNEL_OPTION_DYNAMIC, WTS_CURRENT_SESSION,
    WTS_VIRTUAL_FILE_HANDLE,
};

/// Error returned when opening an RDP Dynamic Virtual Channel.
#[derive(Debug)]
pub enum DvcOpenError {
    /// `WTSVirtualChannelOpenEx` failed — typically because the connected RDP
    /// client does not support `DRDYNVC` or rejected this channel name.
    ChannelUnavailable { channel: String, os_code: u32 },
    /// Unexpected OS/handle error after the channel opened.
    Io(io::Error),
}

impl fmt::Display for DvcOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChannelUnavailable { channel, os_code } => {
                // `WTSVirtualChannelOpenEx` commonly returns Win32 317 (unmapped
                // RDP NTSTATUS) or 31 (ERROR_GEN_FAILURE) when the RDP client
                // does not advertise/accept the requested DVC.
                write!(
                    f,
                    "RDP client does not support DVC {channel:?} (Win32 error {os_code})"
                )
            }
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DvcOpenError {}

impl From<io::Error> for DvcOpenError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<DvcOpenError> for io::Error {
    fn from(err: DvcOpenError) -> Self {
        match err {
            DvcOpenError::Io(e) => e,
            other @ DvcOpenError::ChannelUnavailable { .. } => {
                io::Error::new(io::ErrorKind::NotConnected, other.to_string())
            }
        }
    }
}

/// Read buffer size for raw `ReadFile` chunks (covers both the default 1600-byte
/// chunk length and larger negotiated DVC chunk lengths, plus the 8-byte header).
const READ_BUF_LEN: usize = 32 * 1024 + CHANNEL_PDU_HEADER_LEN;

struct DvcInner {
    wts_handle: HANDLE,
    file_handle: OwnedHandle,
}

unsafe impl Send for DvcInner {}
unsafe impl Sync for DvcInner {}

impl DvcInner {
    fn cancel_io(&self) {
        unsafe {
            CancelIoEx(self.file_handle.raw(), ptr::null());
        }
    }
}

impl Drop for DvcInner {
    fn drop(&mut self) {
        self.cancel_io();
        // `file_handle` drops after `drop()` body; close WTS channel handle here.
        unsafe {
            WTSVirtualChannelClose(self.wts_handle);
        }
    }
}

/// Handle used to cancel pending overlapped I/O during shutdown.
#[derive(Clone)]
pub struct DvcCanceller {
    inner: Arc<DvcInner>,
}

impl DvcCanceller {
    pub fn cancel(&self) {
        self.inner.cancel_io();
    }
}

/// Dedicated DVC reader (runs on its own thread with its own `OVERLAPPED` event).
pub struct DvcReader {
    inner: Arc<DvcInner>,
    event: OwnedHandle,
    buf: Vec<u8>,
    reassembler: PduReassembler,
}

/// Thread-safe DVC writer (serialized via a mutex with its own `OVERLAPPED` event).
#[derive(Clone)]
pub struct DvcWriter {
    inner: Arc<DvcInner>,
    state: Arc<Mutex<OwnedHandle>>,
}

/// Open a named Dynamic Virtual Channel in the current RDP session and split it
/// into independent concurrent reader, writer, and cancellation handles.
pub fn open_dvc(channel_name: &str) -> Result<(DvcReader, DvcWriter, DvcCanceller), DvcOpenError> {
    let c_name = CString::new(channel_name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "channel name contains NUL"))?;

    let wts_handle = unsafe {
        WTSVirtualChannelOpenEx(
            WTS_CURRENT_SESSION,
            c_name.as_ptr() as *mut i8,
            WTS_CHANNEL_OPTION_DYNAMIC,
        )
    };
    if wts_handle.is_null() {
        let os_code = unsafe { GetLastError() };
        return Err(DvcOpenError::ChannelUnavailable {
            channel: channel_name.to_string(),
            os_code,
        });
    }

    let mut query_ptr: *mut c_void = ptr::null_mut();
    let mut query_len: u32 = 0;
    let ok = unsafe {
        WTSVirtualChannelQuery(
            wts_handle,
            WTS_VIRTUAL_FILE_HANDLE,
            &mut query_ptr,
            &mut query_len,
        )
    };
    if ok == FALSE {
        let err = last_os_error("WTSVirtualChannelQuery(WTSVirtualFileHandle)");
        unsafe {
            WTSVirtualChannelClose(wts_handle);
        }
        return Err(DvcOpenError::Io(err));
    }

    let dup_res = (|| -> io::Result<OwnedHandle> {
        if query_ptr.is_null() || (query_len as usize) < size_of::<HANDLE>() {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "WTSVirtualChannelQuery returned invalid handle buffer",
            ));
        }

        let raw_file_handle = unsafe { *(query_ptr as *const HANDLE) };
        let mut dup_handle: HANDLE = ptr::null_mut();
        let current_proc = unsafe { GetCurrentProcess() };
        let dup_ok = unsafe {
            DuplicateHandle(
                current_proc,
                raw_file_handle,
                current_proc,
                &mut dup_handle,
                0,
                FALSE,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if dup_ok == FALSE {
            return Err(last_os_error("DuplicateHandle(WTSVirtualFileHandle)"));
        }

        OwnedHandle::new(dup_handle)
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "duplicated DVC handle is invalid"))
    })();

    unsafe {
        if !query_ptr.is_null() {
            WTSFreeMemory(query_ptr);
        }
    }

    let file_handle = match dup_res {
        Ok(h) => h,
        Err(e) => {
            unsafe {
                WTSVirtualChannelClose(wts_handle);
            }
            return Err(DvcOpenError::Io(e));
        }
    };

    let read_event = create_overlapped_event()?;
    let write_event = create_overlapped_event()?;

    let inner = Arc::new(DvcInner {
        wts_handle,
        file_handle,
    });

    let reader = DvcReader {
        inner: Arc::clone(&inner),
        event: read_event,
        buf: vec![0u8; READ_BUF_LEN],
        reassembler: PduReassembler::new(),
    };
    let writer = DvcWriter {
        inner: Arc::clone(&inner),
        state: Arc::new(Mutex::new(write_event)),
    };
    let canceller = DvcCanceller { inner };

    Ok((reader, writer, canceller))
}

impl DvcReader {
    /// Read the next complete reassembled DVC message from the client.
    ///
    /// Returns `Ok(None)` cleanly when the channel closes or I/O is cancelled.
    pub fn read_message(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            unsafe {
                ResetEvent(self.event.raw());
            }

            let mut ov: OVERLAPPED = unsafe { mem::zeroed() };
            ov.hEvent = self.event.raw();

            let mut bytes_read: u32 = 0;
            let ok = unsafe {
                ReadFile(
                    self.inner.file_handle.raw(),
                    self.buf.as_mut_ptr() as *mut c_void,
                    self.buf.len() as u32,
                    &mut bytes_read,
                    &mut ov,
                )
            };

            if ok == FALSE {
                let code = unsafe { GetLastError() };
                if code == ERROR_IO_PENDING {
                    let ov_ok = unsafe {
                        GetOverlappedResult(
                            self.inner.file_handle.raw(),
                            &mut ov,
                            &mut bytes_read,
                            TRUE,
                        )
                    };
                    if ov_ok == FALSE {
                        let ov_code = unsafe { GetLastError() };
                        if ov_code == ERROR_OPERATION_ABORTED || ov_code == ERROR_BROKEN_PIPE {
                            return Ok(None);
                        }
                        return Err(last_os_error("GetOverlappedResult(DVC ReadFile)"));
                    }
                } else if code == ERROR_OPERATION_ABORTED || code == ERROR_BROKEN_PIPE {
                    return Ok(None);
                } else {
                    return Err(last_os_error("ReadFile(DVC)"));
                }
            }

            if bytes_read == 0 {
                return Ok(None);
            }

            let chunk = &self.buf[..bytes_read as usize];
            match self.reassembler.push_chunk(chunk) {
                Ok(Some(msg)) => return Ok(Some(msg)),
                Ok(None) => continue,
                Err(e) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("DVC PDU reassembly error: {e}"),
                    ));
                }
            }
        }
    }
}

impl DvcWriter {
    /// Write an entire buffer to the DVC (no `CHANNEL_PDU_HEADER` needed—Windows
    /// automatically fragments and frames outgoing writes on `WTSVirtualFileHandle`).
    pub fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        let event = self
            .state
            .lock()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "DVC writer lock poisoned"))?;

        while !data.is_empty() {
            unsafe {
                ResetEvent(event.raw());
            }

            let mut ov: OVERLAPPED = unsafe { mem::zeroed() };
            ov.hEvent = event.raw();

            let chunk_len = data.len().min(u32::MAX as usize) as u32;
            let mut written: u32 = 0;

            let ok = unsafe {
                WriteFile(
                    self.inner.file_handle.raw(),
                    data.as_ptr() as *const c_void,
                    chunk_len,
                    &mut written,
                    &mut ov,
                )
            };

            if ok == FALSE {
                let code = unsafe { GetLastError() };
                if code == ERROR_IO_PENDING {
                    let ov_ok = unsafe {
                        GetOverlappedResult(
                            self.inner.file_handle.raw(),
                            &mut ov,
                            &mut written,
                            TRUE,
                        )
                    };
                    if ov_ok == FALSE {
                        return Err(last_os_error("GetOverlappedResult(DVC WriteFile)"));
                    }
                } else {
                    return Err(last_os_error("WriteFile(DVC)"));
                }
            }

            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "WriteFile(DVC) wrote 0 bytes",
                ));
            }
            data = &data[written as usize..];
        }

        Ok(())
    }
}
