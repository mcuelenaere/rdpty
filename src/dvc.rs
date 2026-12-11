//! Full-duplex RDP Dynamic Virtual Channel (DVC) transport using
//! `WTSVirtualChannelOpenEx` + `WTSVirtualFileHandle` overlapped I/O.
//!
//! Using the underlying file handle with `OVERLAPPED` `ReadFile` / `WriteFile`
//! avoids the classic Win32 `WTSVirtualChannelRead`/`Write` single-thread
//! serialization deadlock when reading and writing concurrently.

use std::ffi::{c_void, CString};
use std::fmt;
use std::io;
use std::mem::size_of;
use std::ptr;
use std::sync::{Arc, Mutex};

use windows::core::{PCSTR, WIN32_ERROR};
use windows::Win32::Foundation::{
    DuplicateHandle, GetLastError, DUPLICATE_SAME_ACCESS, ERROR_BROKEN_PIPE, ERROR_IO_PENDING,
    ERROR_OPERATION_ABORTED, HANDLE,
};
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::RemoteDesktop::{
    WTSFreeMemory, WTSVirtualChannelClose, WTSVirtualChannelOpenEx, WTSVirtualChannelQuery,
    WTSVirtualFileHandle, WTS_CHANNEL_OPTION_DYNAMIC, WTS_CURRENT_SESSION,
};
use windows::Win32::System::Threading::GetCurrentProcess;

use crate::protocol::{PduReassembler, CHANNEL_PDU_HEADER_LEN};
use crate::win32::{create_overlapped_event, reset_event, win_error, OwnedHandle};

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
            let _ = CancelIoEx(self.file_handle.raw(), None);
        }
    }
}

impl Drop for DvcInner {
    fn drop(&mut self) {
        self.cancel_io();
        // `file_handle` drops after `drop()` body; close WTS channel handle here.
        unsafe {
            let _ = WTSVirtualChannelClose(self.wts_handle);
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
            PCSTR(c_name.as_ptr() as *const u8),
            WTS_CHANNEL_OPTION_DYNAMIC,
        )
    }
    .map_err(|err| {
        let os_code = WIN32_ERROR::from_error(&err)
            .map(|w| w.0)
            .unwrap_or_else(|| unsafe { GetLastError().0 });
        DvcOpenError::ChannelUnavailable {
            channel: channel_name.to_string(),
            os_code,
        }
    })?;

    let mut query_ptr: *mut c_void = ptr::null_mut();
    let mut query_len: u32 = 0;
    if let Err(e) = unsafe {
        WTSVirtualChannelQuery(
            wts_handle,
            WTSVirtualFileHandle,
            &mut query_ptr,
            &mut query_len,
        )
    } {
        unsafe {
            let _ = WTSVirtualChannelClose(wts_handle);
        }
        return Err(DvcOpenError::Io(win_error(
            "WTSVirtualChannelQuery(WTSVirtualFileHandle)",
            e,
        )));
    }

    let dup_res = (|| -> io::Result<OwnedHandle> {
        if query_ptr.is_null() || (query_len as usize) < size_of::<HANDLE>() {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "WTSVirtualChannelQuery returned invalid handle buffer",
            ));
        }

        let raw_file_handle = unsafe { *(query_ptr as *const HANDLE) };
        let mut dup_handle = HANDLE::default();
        let current_proc = unsafe { GetCurrentProcess() };
        unsafe {
            DuplicateHandle(
                current_proc,
                raw_file_handle,
                current_proc,
                &mut dup_handle,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        }
        .map_err(|e| win_error("DuplicateHandle(WTSVirtualFileHandle)", e))?;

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
                let _ = WTSVirtualChannelClose(wts_handle);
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
            reset_event(&self.event);

            let mut ov = OVERLAPPED {
                hEvent: self.event.raw(),
                ..Default::default()
            };

            let mut bytes_read: u32 = 0;
            let read_res = unsafe {
                ReadFile(
                    self.inner.file_handle.raw(),
                    Some(&mut self.buf),
                    Some(&mut bytes_read),
                    Some(&mut ov),
                )
            };

            if let Err(e) = read_res {
                match WIN32_ERROR::from_error(&e) {
                    Some(ERROR_IO_PENDING) => {
                        if let Err(ov_err) = unsafe {
                            GetOverlappedResult(
                                self.inner.file_handle.raw(),
                                &ov,
                                &mut bytes_read,
                                true,
                            )
                        } {
                            if matches!(
                                WIN32_ERROR::from_error(&ov_err),
                                Some(ERROR_OPERATION_ABORTED | ERROR_BROKEN_PIPE)
                            ) {
                                return Ok(None);
                            }
                            return Err(win_error("GetOverlappedResult(DVC ReadFile)", ov_err));
                        }
                    }
                    Some(ERROR_OPERATION_ABORTED | ERROR_BROKEN_PIPE) => {
                        return Ok(None);
                    }
                    _ => {
                        return Err(win_error("ReadFile(DVC)", e));
                    }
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
            reset_event(&event);

            let mut ov = OVERLAPPED {
                hEvent: event.raw(),
                ..Default::default()
            };

            let chunk_len = data.len().min(u32::MAX as usize);
            let mut written: u32 = 0;

            let write_res = unsafe {
                WriteFile(
                    self.inner.file_handle.raw(),
                    Some(&data[..chunk_len]),
                    Some(&mut written),
                    Some(&mut ov),
                )
            };

            if let Err(e) = write_res {
                if WIN32_ERROR::from_error(&e) == Some(ERROR_IO_PENDING) {
                    unsafe {
                        GetOverlappedResult(self.inner.file_handle.raw(), &ov, &mut written, true)
                    }
                    .map_err(|ov_err| win_error("GetOverlappedResult(DVC WriteFile)", ov_err))?;
                } else {
                    return Err(win_error("WriteFile(DVC)", e));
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
