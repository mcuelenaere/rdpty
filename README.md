# `rdpty`

Zero-dependency Rust prototype for streaming a **Windows ConPTY** shell directly over an **RDP Dynamic Virtual Channel (DVC)**.

- **Remote-side binary (`rdpty.exe`):** Runs inside an active Windows RDP session with **no administrator rights required**.
- **Shared wire codec (`rdpty::protocol`):** Platform-independent framing module you can reuse directly on your open-source RDP client side.

## Architecture

```text
Custom RDP Client (DRDYNVC)
   │  DVC name: "rdpty::v1"
   │  Framed messages: [type: u8][len: u32 LE][payload]
   ▼
Windows RDP Session (rdpty.exe, standard user)
   ├── WTSVirtualChannelOpenEx(WTS_CURRENT_SESSION, "rdpty::v1", WTS_CHANNEL_OPTION_DYNAMIC)
   ├── WTSVirtualChannelQuery(WTSVirtualFileHandle) + DuplicateHandle
   │     ├── Reader thread: OVERLAPPED ReadFile + CHANNEL_PDU_HEADER reassembly
   │     └── Writer thread: OVERLAPPED WriteFile (raw payload, Windows handles fragmentation)
   └── CreatePseudoConsole (ConPTY) + ResizePseudoConsole + CreateProcessW
```

Why `WTSVirtualFileHandle` + `OVERLAPPED` I/O instead of `WTSVirtualChannelRead`/`Write`?
`WTSVirtualChannelRead` and `WTSVirtualChannelWrite` are not full-duplex thread-safe on the same handle; using the duplicated `WTSVirtualFileHandle` with per-thread `OVERLAPPED` events allows simultaneous non-blocking reads and writes, plus clean cancellation via `CancelIoEx`.

## Wire Protocol

Every message carried over the DVC byte stream uses a 5-byte little-endian header:

```text
+----------+----------------------+------------------------+
| type: u8 | payload_len: u32 LE  | payload: [u8; len]     |
+----------+----------------------+------------------------+
```

| Type | Name | Direction | Payload |
| :--- | :--- | :--- | :--- |
| `0x01` | `Data` | Bidirectional | Raw VT100/ANSI terminal bytes |
| `0x02` | `Resize` | Client → Server | `cols: u16 LE`, `rows: u16 LE` |
| `0x03` | `Exit` | Server → Client | `exit_code: u32 LE` |
| `0x04` | `Error` | Server → Client | UTF-8 error message |
| `0x05` | `Start` | Client → Server | `cols: u16 LE`, `rows: u16 LE`, `cmd: UTF-8` (optional; used with `--wait-for-start`) |
| `0x06` | `Ping` | Bidirectional | Arbitrary opaque bytes |
| `0x07` | `Pong` | Bidirectional | Echoed payload from `Ping` |

## Client Integration Notes

In your open-source RDP client (e.g., IronRDP, FreeRDP, or custom `DRDYNVC` handler):

1. Register a DVC listener for `"rdpty::v1"` (over `drdynvc`).
2. Feed incoming DVC bytes into `rdpty::protocol::FrameDecoder`:
   - `Frame::Data(bytes)` → write straight to your local terminal emulator / `stdout`.
   - `Frame::Exit(code)` → close tab / report remote exit code.
   - `Frame::Error(msg)` → display server error.
3. Encode local terminal input and resize events via `Frame::Data` / `Frame::Resize` and write them to the DVC channel.
   *(If you run the server with `--wait-for-start`, send `Frame::Start { cols, rows, command }` immediately after the DVC channel opens.)*

## Building & Running

### Run protocol unit tests (macOS / Linux / Windows)
```bash
cargo test
```

### Cross-compile the Windows `.exe` from macOS/Linux
```bash
cargo build --release --target x86_64-pc-windows-gnu
# Output: target/x86_64-pc-windows-gnu/release/rdpty.exe
```

### Native Windows build (MSVC)
```powershell
cargo build --release
```

### Run inside a Windows RDP session
```powershell
# Immediate PowerShell session (120x30 default, resizes dynamically on Frame::Resize)
.\rdpty.exe

# Wait for client to send Start(cols, rows, cmd) and keep serving new sessions
.\rdpty.exe --wait-for-start --retry-ms 1000 --loop

# Custom channel name / shell
.\rdpty.exe --channel my::term --cmd "cmd.exe"
```
