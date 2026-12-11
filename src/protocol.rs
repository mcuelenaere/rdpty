//! Wire protocol framing and RDP DVC `CHANNEL_PDU_HEADER` reassembly.
//!
//! This module is platform-independent so both the Windows remote agent and a
//! custom open-source RDP client can share the exact same frame codec.
//!
//! ## Wire Format (`rdpty::v1`)
//!
//! Every message carried inside the DVC byte stream is framed with a 9-byte
//! little-endian header supporting multiple parallel ConPTY shells over a
//! single DVC connection:
//!
//! ```text
//! +----------+---------------------+----------------------+------------------------+
//! | type: u8 | session_id: u32 LE  | payload_len: u32 LE  | payload: [u8; len]     |
//! +----------+---------------------+----------------------+------------------------+
//! ```
//!
//! | Type   | Name     | Direction       | `session_id` | Payload                                             |
//! |--------|----------|-----------------|--------------|-----------------------------------------------------|
//! | `0x01` | `Data`   | Bidirectional   | Shell ID     | Raw VT100/ANSI terminal bytes                       |
//! | `0x02` | `Resize` | Client → Server | Shell ID     | `cols: u16 LE`, `rows: u16 LE`                      |
//! | `0x03` | `Exit`   | Server → Client | Shell ID     | `exit_code: u32 LE`                                 |
//! | `0x04` | `Error`  | Server → Client | Shell or `0` | UTF-8 error message                                 |
//! | `0x05` | `Start`  | Client → Server | Shell ID     | `cols: u16 LE`, `rows: u16 LE`, `cmd: UTF-8` (opt.) |
//! | `0x06` | `Ping`   | Bidirectional   | `0`          | Arbitrary opaque bytes                              |
//! | `0x07` | `Pong`   | Bidirectional   | `0`          | Echoed payload from `Ping`                          |
//! | `0x08` | `Close`  | Client → Server | Shell ID     | Empty (0 bytes); terminates that shell              |

use std::fmt;

/// Default RDP Dynamic Virtual Channel name.
pub const DEFAULT_CHANNEL_NAME: &str = "rdpty::v1";

/// Reserved session ID for channel-wide control frames (`Ping`, `Pong`, channel errors).
pub const SESSION_ID_CONTROL: u32 = 0;

/// Default shell session ID used in `--immediate` (non-`--wait-for-start`) mode.
pub const DEFAULT_IMMEDIATE_SESSION_ID: u32 = 1;

/// Frame header size in bytes (`1` byte type + `4` bytes session_id + `4` bytes payload length).
pub const FRAME_HEADER_LEN: usize = 9;

/// Defensive maximum frame payload length (1 MiB) to guard against corrupt streams.
pub const MAX_PAYLOAD_LEN: usize = 1024 * 1024;

/// Size of Windows `CHANNEL_PDU_HEADER` (`length: u32` + `flags: u32`).
pub const CHANNEL_PDU_HEADER_LEN: usize = 8;

/// Standard default RDP virtual channel chunk size (`CHANNEL_CHUNK_LENGTH`).
pub const CHANNEL_CHUNK_LENGTH: usize = 1600;

/// First fragment of a virtual channel write (`CHANNEL_FLAG_FIRST`).
pub const CHANNEL_FLAG_FIRST: u32 = 0x01;

/// Last fragment of a virtual channel write (`CHANNEL_FLAG_LAST`).
pub const CHANNEL_FLAG_LAST: u32 = 0x02;

/// Single-chunk message (`CHANNEL_FLAG_FIRST | CHANNEL_FLAG_LAST`).
pub const CHANNEL_FLAG_ONLY: u32 = CHANNEL_FLAG_FIRST | CHANNEL_FLAG_LAST;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// Raw terminal byte stream (client keystrokes or ConPTY VT output) for `session_id`.
    Data { session_id: u32, data: Vec<u8> },
    /// Terminal resize notification (`cols`, `rows`) for `session_id`.
    Resize {
        session_id: u32,
        cols: u16,
        rows: u16,
    },
    /// Child shell process for `session_id` exited with `exit_code`.
    Exit { session_id: u32, exit_code: u32 },
    /// Server-side error description (`session_id = 0` for channel-level errors).
    Error { session_id: u32, message: String },
    /// Spawn a new parallel ConPTY shell under `session_id`.
    Start {
        session_id: u32,
        cols: u16,
        rows: u16,
        command: String,
    },
    /// Channel-level liveness / RTT probe (`session_id = 0` on wire).
    Ping(Vec<u8>),
    /// Response to `Ping` (`session_id = 0` on wire).
    Pong(Vec<u8>),
    /// Terminate and close `session_id` without closing sibling shells or the DVC.
    Close { session_id: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    UnknownFrameType(u8),
    PayloadTooLarge(usize),
    InvalidPayload {
        kind: &'static str,
        expected: &'static str,
        got: usize,
    },
    InvalidUtf8,
    TruncatedPduHeader(usize),
    UnexpectedPduFragment,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownFrameType(t) => write!(f, "unknown frame type: 0x{t:02x}"),
            Self::PayloadTooLarge(len) => {
                write!(
                    f,
                    "frame payload too large: {len} bytes (max {MAX_PAYLOAD_LEN})"
                )
            }
            Self::InvalidPayload {
                kind,
                expected,
                got,
            } => {
                write!(
                    f,
                    "invalid {kind} payload length: expected {expected}, got {got}"
                )
            }
            Self::InvalidUtf8 => write!(f, "invalid UTF-8 in string payload"),
            Self::TruncatedPduHeader(n) => {
                write!(
                    f,
                    "truncated CHANNEL_PDU_HEADER: got {n} bytes (need {CHANNEL_PDU_HEADER_LEN})"
                )
            }
            Self::UnexpectedPduFragment => {
                write!(
                    f,
                    "received continuation PDU chunk without CHANNEL_FLAG_FIRST"
                )
            }
        }
    }
}

impl std::error::Error for ProtocolError {}

impl Frame {
    /// Return the session ID associated with this frame (`0` for `Ping`/`Pong`).
    pub fn session_id(&self) -> u32 {
        match self {
            Self::Data { session_id, .. }
            | Self::Resize { session_id, .. }
            | Self::Exit { session_id, .. }
            | Self::Error { session_id, .. }
            | Self::Start { session_id, .. }
            | Self::Close { session_id } => *session_id,
            Self::Ping(_) | Self::Pong(_) => SESSION_ID_CONTROL,
        }
    }

    /// Encode a frame into wire bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    /// Append the encoded frame into `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Frame::Data { session_id, data } => write_raw_frame(out, 0x01, *session_id, data),
            Frame::Resize {
                session_id,
                cols,
                rows,
            } => {
                let mut payload = [0u8; 4];
                payload[0..2].copy_from_slice(&cols.to_le_bytes());
                payload[2..4].copy_from_slice(&rows.to_le_bytes());
                write_raw_frame(out, 0x02, *session_id, &payload);
            }
            Frame::Exit {
                session_id,
                exit_code,
            } => {
                write_raw_frame(out, 0x03, *session_id, &exit_code.to_le_bytes());
            }
            Frame::Error {
                session_id,
                message,
            } => {
                write_raw_frame(out, 0x04, *session_id, message.as_bytes());
            }
            Frame::Start {
                session_id,
                cols,
                rows,
                command,
            } => {
                let cmd_bytes = command.as_bytes();
                let total_len = 4 + cmd_bytes.len();
                out.reserve(FRAME_HEADER_LEN + total_len);
                out.push(0x05);
                out.extend_from_slice(&session_id.to_le_bytes());
                out.extend_from_slice(&(total_len as u32).to_le_bytes());
                out.extend_from_slice(&cols.to_le_bytes());
                out.extend_from_slice(&rows.to_le_bytes());
                out.extend_from_slice(cmd_bytes);
            }
            Frame::Ping(bytes) => write_raw_frame(out, 0x06, SESSION_ID_CONTROL, bytes),
            Frame::Pong(bytes) => write_raw_frame(out, 0x07, SESSION_ID_CONTROL, bytes),
            Frame::Close { session_id } => write_raw_frame(out, 0x08, *session_id, &[]),
        }
    }

    /// Decode a single frame from a known type tag, session ID, and payload slice.
    pub fn decode_parts(tag: u8, session_id: u32, payload: &[u8]) -> Result<Self, ProtocolError> {
        match tag {
            0x01 => Ok(Frame::Data {
                session_id,
                data: payload.to_vec(),
            }),
            0x02 => {
                if payload.len() != 4 {
                    return Err(ProtocolError::InvalidPayload {
                        kind: "Resize",
                        expected: "4 bytes",
                        got: payload.len(),
                    });
                }
                let cols = u16::from_le_bytes([payload[0], payload[1]]);
                let rows = u16::from_le_bytes([payload[2], payload[3]]);
                Ok(Frame::Resize {
                    session_id,
                    cols,
                    rows,
                })
            }
            0x03 => {
                if payload.len() != 4 {
                    return Err(ProtocolError::InvalidPayload {
                        kind: "Exit",
                        expected: "4 bytes",
                        got: payload.len(),
                    });
                }
                let exit_code =
                    u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                Ok(Frame::Exit {
                    session_id,
                    exit_code,
                })
            }
            0x04 => {
                let message = std::str::from_utf8(payload)
                    .map_err(|_| ProtocolError::InvalidUtf8)?
                    .to_owned();
                Ok(Frame::Error {
                    session_id,
                    message,
                })
            }
            0x05 => {
                if payload.len() < 4 {
                    return Err(ProtocolError::InvalidPayload {
                        kind: "Start",
                        expected: ">= 4 bytes",
                        got: payload.len(),
                    });
                }
                let cols = u16::from_le_bytes([payload[0], payload[1]]);
                let rows = u16::from_le_bytes([payload[2], payload[3]]);
                let command = std::str::from_utf8(&payload[4..])
                    .map_err(|_| ProtocolError::InvalidUtf8)?
                    .to_owned();
                Ok(Frame::Start {
                    session_id,
                    cols,
                    rows,
                    command,
                })
            }
            0x06 => Ok(Frame::Ping(payload.to_vec())),
            0x07 => Ok(Frame::Pong(payload.to_vec())),
            0x08 => {
                if !payload.is_empty() {
                    return Err(ProtocolError::InvalidPayload {
                        kind: "Close",
                        expected: "0 bytes",
                        got: payload.len(),
                    });
                }
                Ok(Frame::Close { session_id })
            }
            other => Err(ProtocolError::UnknownFrameType(other)),
        }
    }
}

fn write_raw_frame(out: &mut Vec<u8>, tag: u8, session_id: u32, payload: &[u8]) {
    out.reserve(FRAME_HEADER_LEN + payload.len());
    out.push(tag);
    out.extend_from_slice(&session_id.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
}

/// Incremental stream decoder that turns arbitrary byte chunks into `Frame`s.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Feed newly arrived DVC payload bytes into the decoder.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Attempt to decode the next complete frame from the internal buffer.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, ProtocolError> {
        if self.buf.len() < FRAME_HEADER_LEN {
            return Ok(None);
        }

        let tag = self.buf[0];
        let session_id =
            u32::from_le_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]);
        let payload_len =
            u32::from_le_bytes([self.buf[5], self.buf[6], self.buf[7], self.buf[8]]) as usize;

        if payload_len > MAX_PAYLOAD_LEN {
            self.buf.clear();
            return Err(ProtocolError::PayloadTooLarge(payload_len));
        }

        let total_len = FRAME_HEADER_LEN + payload_len;
        if self.buf.len() < total_len {
            return Ok(None);
        }

        let res = Frame::decode_parts(tag, session_id, &self.buf[FRAME_HEADER_LEN..total_len]);
        self.buf.drain(..total_len);
        Ok(Some(res?))
    }
}

/// Reassembles fragmented RDP virtual channel PDUs read from a Windows
/// `WTSVirtualFileHandle` (`ReadFile` prepends an 8-byte `CHANNEL_PDU_HEADER`).
#[derive(Debug, Default)]
pub struct PduReassembler {
    in_progress: bool,
    buf: Vec<u8>,
}

impl PduReassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Process one raw `ReadFile` buffer that starts with `CHANNEL_PDU_HEADER`.
    ///
    /// Returns `Ok(Some(message))` once a chunk with `CHANNEL_FLAG_LAST` completes
    /// the logical write, or `Ok(None)` when waiting for subsequent fragments.
    pub fn push_chunk(&mut self, raw_chunk: &[u8]) -> Result<Option<Vec<u8>>, ProtocolError> {
        if raw_chunk.len() < CHANNEL_PDU_HEADER_LEN {
            return Err(ProtocolError::TruncatedPduHeader(raw_chunk.len()));
        }

        let total_len = u32::from_le_bytes([
            raw_chunk[0],
            raw_chunk[1],
            raw_chunk[2],
            raw_chunk[3],
        ]) as usize;
        let flags = u32::from_le_bytes([
            raw_chunk[4],
            raw_chunk[5],
            raw_chunk[6],
            raw_chunk[7],
        ]);
        let data = &raw_chunk[CHANNEL_PDU_HEADER_LEN..];

        let is_first = (flags & CHANNEL_FLAG_FIRST) != 0;
        let is_last = (flags & CHANNEL_FLAG_LAST) != 0;

        if is_first && is_last {
            self.in_progress = false;
            self.buf.clear();
            return Ok(Some(data.to_vec()));
        }

        if is_first {
            if total_len > MAX_PAYLOAD_LEN + FRAME_HEADER_LEN {
                self.in_progress = false;
                self.buf.clear();
                return Err(ProtocolError::PayloadTooLarge(total_len));
            }
            self.buf.clear();
            self.buf.reserve(total_len.min(64 * 1024));
            self.buf.extend_from_slice(data);
            self.in_progress = true;
            return Ok(None);
        }

        if !self.in_progress {
            return Err(ProtocolError::UnexpectedPduFragment);
        }

        if self.buf.len().saturating_add(data.len()) > MAX_PAYLOAD_LEN + FRAME_HEADER_LEN {
            self.in_progress = false;
            self.buf.clear();
            return Err(ProtocolError::PayloadTooLarge(self.buf.len() + data.len()));
        }

        self.buf.extend_from_slice(data);

        if is_last {
            self.in_progress = false;
            return Ok(Some(std::mem::take(&mut self.buf)));
        }

        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pdu_chunk(total_len: u32, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(CHANNEL_PDU_HEADER_LEN + body.len());
        out.extend_from_slice(&total_len.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn round_trip_all_multiplexed_frames() {
        let frames = vec![
            Frame::Start {
                session_id: 1,
                cols: 120,
                rows: 30,
                command: "pwsh.exe".to_string(),
            },
            Frame::Start {
                session_id: 2,
                cols: 80,
                rows: 24,
                command: "cmd.exe".to_string(),
            },
            Frame::Data {
                session_id: 1,
                data: b"echo hello\r\n".to_vec(),
            },
            Frame::Resize {
                session_id: 2,
                cols: 132,
                rows: 43,
            },
            Frame::Close { session_id: 2 },
            Frame::Exit {
                session_id: 1,
                exit_code: 0,
            },
            Frame::Exit {
                session_id: 2,
                exit_code: 42,
            },
            Frame::Error {
                session_id: 3,
                message: "spawn failed".to_string(),
            },
            Frame::Ping(vec![1, 2, 3, 4]),
            Frame::Pong(vec![1, 2, 3, 4]),
        ];

        let mut wire = Vec::new();
        for f in &frames {
            f.encode_into(&mut wire);
        }

        // Feed byte-by-byte to exercise partial header & payload handling.
        let mut dec = FrameDecoder::new();
        let mut decoded = Vec::new();
        for b in wire {
            dec.push(&[b]);
            while let Some(frame) = dec.next_frame().unwrap() {
                decoded.push(frame);
            }
        }

        assert_eq!(decoded, frames);
        assert_eq!(frames[0].session_id(), 1);
        assert_eq!(frames[1].session_id(), 2);
        assert_eq!(frames[8].session_id(), SESSION_ID_CONTROL);
    }

    #[test]
    fn pdu_reassembler_handles_single_and_multi_chunk() {
        let mut r = PduReassembler::new();

        // Single chunk (CHANNEL_FLAG_ONLY)
        let single = make_pdu_chunk(5, CHANNEL_FLAG_ONLY, b"hello");
        assert_eq!(r.push_chunk(&single).unwrap(), Some(b"hello".to_vec()));

        // 3-chunk fragmented message
        let c1 = make_pdu_chunk(11, CHANNEL_FLAG_FIRST, b"hel");
        let c2 = make_pdu_chunk(11, 0, b"lo ");
        let c3 = make_pdu_chunk(11, CHANNEL_FLAG_LAST, b"world");
        assert_eq!(r.push_chunk(&c1).unwrap(), None);
        assert_eq!(r.push_chunk(&c2).unwrap(), None);
        assert_eq!(r.push_chunk(&c3).unwrap(), Some(b"hello world".to_vec()));
    }

    #[test]
    fn pdu_reassembler_rejects_orphan_fragment_and_truncated_header() {
        let mut r = PduReassembler::new();
        assert_eq!(
            r.push_chunk(&[1, 2, 3]),
            Err(ProtocolError::TruncatedPduHeader(3))
        );

        let orphan = make_pdu_chunk(10, CHANNEL_FLAG_LAST, b"abc");
        assert_eq!(
            r.push_chunk(&orphan),
            Err(ProtocolError::UnexpectedPduFragment)
        );
    }

    #[test]
    fn decoder_rejects_oversized_and_invalid_payloads() {
        let mut dec = FrameDecoder::new();
        // Resize (tag=0x02, session_id=1, len=2 instead of 4)
        dec.push(&[0x02, 1, 0, 0, 0, 2, 0, 0, 0, 80, 0]);
        assert!(matches!(
            dec.next_frame(),
            Err(ProtocolError::InvalidPayload { kind: "Resize", .. })
        ));

        // Close with non-empty payload
        dec.push(&[0x08, 1, 0, 0, 0, 1, 0, 0, 0, 0xFF]);
        assert!(matches!(
            dec.next_frame(),
            Err(ProtocolError::InvalidPayload { kind: "Close", .. })
        ));

        // Oversized payload
        let huge = (MAX_PAYLOAD_LEN as u32) + 1;
        let mut bad = vec![0x01, 0, 0, 0, 0];
        bad.extend_from_slice(&huge.to_le_bytes());
        dec.push(&bad);
        assert_eq!(
            dec.next_frame(),
            Err(ProtocolError::PayloadTooLarge(huge as usize))
        );
    }
}
