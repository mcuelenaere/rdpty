# `rdpty`

Lightweight Rust agent (built on `windows-rs`) for streaming a **Windows ConPTY** shell directly over an **RDP Dynamic Virtual Channel (DVC)**.

- **Single portable Windows binary (`rdpty.exe`):** Runs as a windowless per-user system tray agent inside an active Windows RDP session with **no administrator rights required**.
- **Self-installing per-user autostart:** Built-in `--install` / `--uninstall` and tray menu toggle using `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` and `%LOCALAPPDATA%\Programs\rdpty\rdpty.exe` (no UAC prompt, no SCM service required).
- **Shared wire codec (`rdpty::protocol`):** Zero-dependency, platform-independent framing module you can reuse directly on your open-source RDP client side.

## Architecture

```text
Custom RDP Client (DRDYNVC)
   │  DVC name: "rdpty::v1"
   │  Multiplexed frames: [type: u8][session_id: u32 LE][len: u32 LE][payload]
   ▼
Windows RDP Session (rdpty.exe, standard user, tray agent)
   ├── Hidden Win32 window: Shell_NotifyIconW + WM_WTSSESSION_CHANGE + TaskbarCreated
   ├── Single-instance guard: Local\rdpty_tray_<channel> mutex
   ├── WTSVirtualChannelOpenEx(WTS_CURRENT_SESSION, "rdpty::v1", WTS_CHANNEL_OPTION_DYNAMIC)
   ├── WTSVirtualChannelQuery(WTSVirtualFileHandle) + DuplicateHandle
   │     ├── Reader thread: OVERLAPPED ReadFile + CHANNEL_PDU_HEADER reassembly
   │     └── Writer (mutex): OVERLAPPED WriteFile (raw payload, Windows handles fragmentation)
   └── N parallel ConPTY shells: CreatePseudoConsole + ResizePseudoConsole + CreateProcessW
```

Why a per-user tray agent instead of a Session 0 Windows Service?
- Registering/managing a Windows Service requires Administrator privileges.
- Session 0 isolation prevents tray icons (`Shell_NotifyIconW`) and cannot directly open `WTS_CURRENT_SESSION` or spawn a user shell without `LocalSystem` token impersonation.
- Running inside the user's session with `HKCU\...\Run` + `WTSRegisterSessionNotification` keeps the agent alive across RDP disconnects/reconnects and wakes immediately on `WTS_REMOTE_CONNECT`, with zero elevation.

Why `WTSVirtualFileHandle` + `OVERLAPPED` I/O instead of `WTSVirtualChannelRead`/`Write`?
`WTSVirtualChannelRead` and `WTSVirtualChannelWrite` are not full-duplex thread-safe on the same handle; using the duplicated `WTSVirtualFileHandle` with per-thread `OVERLAPPED` events allows simultaneous non-blocking reads and writes, plus clean cancellation via `CancelIoEx`.

## Wire Protocol

Every message carried over the DVC byte stream uses a 9-byte little-endian header multiplexing up to 32 parallel ConPTY shells over a single open DVC:

```text
+----------+---------------------+----------------------+------------------------+
| type: u8 | session_id: u32 LE  | payload_len: u32 LE  | payload: [u8; len]     |
+----------+---------------------+----------------------+------------------------+
```

| Type | Name | Direction | `session_id` | Payload |
| :--- | :--- | :--- | :--- | :--- |
| `0x01` | `Data` | Bidirectional | Shell ID | Raw VT100/ANSI terminal bytes |
| `0x02` | `Resize` | Client → Server | Shell ID | `cols: u16 LE`, `rows: u16 LE` |
| `0x03` | `Exit` | Server → Client | Shell ID | `exit_code: u32 LE` |
| `0x04` | `Error` | Server → Client | Shell or `0` | UTF-8 error message |
| `0x05` | `Start` | Client → Server | Shell ID | `cols: u16 LE`, `rows: u16 LE`, `cmd: UTF-8` (optional; spawns a new parallel shell) |
| `0x06` | `Ping` | Bidirectional | `0` | Arbitrary opaque bytes |
| `0x07` | `Pong` | Bidirectional | `0` | Echoed payload from `Ping` |
| `0x08` | `Close` | Client → Server | Shell ID | Empty (0 bytes); terminates that shell without affecting siblings |

## Client Integration Notes

In your open-source RDP client (e.g., IronRDP, FreeRDP, or custom `DRDYNVC` handler):

1. Register a DVC listener for `"rdpty::v1"` (over `drdynvc`).
2. Feed incoming DVC bytes into `rdpty::protocol::FrameDecoder` and route by `session_id`:
   - `Frame::Data { session_id, data }` → write straight to that tab's terminal emulator.
   - `Frame::Exit { session_id, exit_code }` → close tab / report remote exit code.
   - `Frame::Error { session_id, message }` → display server error (`session_id == 0` is channel-wide).
3. Send `Frame::Start { session_id, cols, rows, command }` whenever the user opens a new terminal tab, `Frame::Data` / `Frame::Resize` for I/O and viewport changes, and `Frame::Close { session_id }` when closing a tab.
   *(In `--immediate` mode, `rdpty` also eagerly spawns an initial shell under `session_id = 1` on DVC open.)*

## Download

Prebuilt standalone Windows binaries (`rdpty.exe` and `rdpty-windows-x86_64.zip`, statically linked with no VC++ Redistributable required) are published on the [GitHub Releases](https://github.com/mcuelenaere/rdpty/releases) page along with `SHA256SUMS.txt`.

> **Note:** Release binaries are currently not Authenticode-signed, so Windows SmartScreen may display a warning on first run. Verify the checksum against `SHA256SUMS.txt` or build from source below.

## Building & Running

### Run unit tests (macOS / Linux / Windows)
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

### Run on Windows (no administrator rights required)

#### Tray agent & portable self-install (default)
```powershell
# Double-click rdpty.exe (or run with no args) to launch the system tray agent
.\rdpty.exe

# Self-install to %LOCALAPPDATA%\Programs\rdpty\rdpty.exe, enable sign-in autostart, and start now
.\rdpty.exe --install

# Install with custom defaults (persisted into HKCU\...\Run)
.\rdpty.exe --install --channel my::term --cmd "pwsh.exe"

# Check version or agent / install / autostart / log status
.\rdpty.exe --version
.\rdpty.exe --status

# Remove sign-in autostart, stop the running tray agent, and remove the installed copy
.\rdpty.exe --uninstall
```

Tray icon status badge colors:
- **Gray:** Standby — waiting for an active RDP session or connected via an RDP client that does not support `rdpty::v1` (backs off up to 60s and wakes immediately on RDP reconnect)
- **Blue:** Active RDP session with DVC open, listening for client `Start`
- **Green:** Shell session connected
- **Red:** Runtime DVC/ConPTY error (hover tooltip or click **Open Log File**)

Logs are written to `%LOCALAPPDATA%\rdpty\rdpty.log` (automatically rotated at 512 KiB).

#### Foreground console mode (`--no-tray`)
```powershell
# Immediate PowerShell session (120x30 default, resizes dynamically on Frame::Resize)
.\rdpty.exe --no-tray

# Wait for client to send Start(cols, rows, cmd) and keep serving new sessions
.\rdpty.exe --no-tray --wait-for-start --retry-ms 1000 --loop

# Custom channel name / shell
.\rdpty.exe --no-tray --channel my::term --cmd "cmd.exe"
```

## Security & Trust Model

- `rdpty` runs inside your interactive Windows RDP session as your standard user account (never elevated) and executes commands received in `Frame::Start` under that user's token.
- There is no separate authentication layer on top of the RDP Dynamic Virtual Channel — trust is inherited from the RDP session itself. Anyone who can connect to your RDP session with a client implementing `rdpty::v1` can already interact with your desktop, so only run `rdpty` in sessions where you trust the connecting RDP client.

## License

Dual-licensed under either of:

- [MIT License](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option.
