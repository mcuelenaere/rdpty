//! Bidirectional multiplexed bridge connecting a single RDP Dynamic Virtual
//! Channel (`dvc`) to one or more parallel Windows ConPTY shells (`conpty`),
//! with race-free external cancellation and live state reporting for the tray agent.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::conpty::{spawn_conpty, ConPtyControl};
use crate::dvc::{open_dvc, DvcCanceller, DvcOpenError, DvcWriter};
use crate::log;
use crate::protocol::{Frame, FrameDecoder, DEFAULT_IMMEDIATE_SESSION_ID, SESSION_ID_CONTROL};
use crate::win32::{create_event, set_event, wait_multiple, OwnedHandle, ResetEvent, HANDLE};

/// Defensive cap on simultaneous ConPTY shells per DVC connection.
pub const MAX_CONCURRENT_SHELLS: usize = 32;

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub channel_name: String,
    pub command: String,
    pub cols: u16,
    pub rows: u16,
    pub wait_for_start: bool,
    /// When `true` (e.g., single-shot `--no-tray`), close the DVC and return
    /// once all active shells have exited.
    pub exit_when_empty: bool,
}

/// Live status of the background `rdpty` agent, reflected in the tray icon and menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentState {
    WaitingForRdp,
    UnsupportedClient { channel: String },
    Listening { channel: String },
    Connected { active_shells: usize, summary: String },
    Error { message: String },
}

impl AgentState {
    pub fn tooltip(&self) -> String {
        match self {
            Self::WaitingForRdp => "rdpty — Waiting for RDP session".to_string(),
            Self::UnsupportedClient { channel } => {
                format!("rdpty — Standby (RDP client lacks {channel})")
            }
            Self::Listening { channel } => format!("rdpty — Listening ({channel})"),
            Self::Connected { summary, .. } => format!("rdpty — Connected: {summary}"),
            Self::Error { message } => format!("rdpty — Error: {message}"),
        }
    }

    pub fn menu_label(&self) -> String {
        match self {
            Self::WaitingForRdp => "Status: Waiting for RDP session".to_string(),
            Self::UnsupportedClient { channel } => {
                format!("Status: Standby (client lacks {channel})")
            }
            Self::Listening { channel } => format!("Status: Listening ({channel})"),
            Self::Connected { summary, .. } => format!("Status: Connected ({summary})"),
            Self::Error { message } => {
                let short: String = message.chars().take(60).collect();
                if message.chars().count() > 60 {
                    format!("Status: Error ({short}...)")
                } else {
                    format!("Status: Error ({short})")
                }
            }
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    pub fn active_shells(&self) -> usize {
        match self {
            Self::Connected { active_shells, .. } => *active_shells,
            _ => 0,
        }
    }
}

/// Reason a wait on `SessionControl::wait_or_wake` finished.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum WaitOutcome {
    Shutdown,
    Woken,
    Timeout,
}

/// Error returned by `run_session_with_control`, distinguishing unsupported RDP
/// clients from genuine runtime failures.
#[derive(Debug)]
pub enum SessionError {
    ChannelUnavailable { channel: String, os_code: u32 },
    Io(io::Error),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChannelUnavailable { channel, os_code } => {
                write!(
                    f,
                    "RDP client does not support DVC {channel:?} (Win32 error {os_code})"
                )
            }
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<DvcOpenError> for SessionError {
    fn from(err: DvcOpenError) -> Self {
        match err {
            DvcOpenError::ChannelUnavailable { channel, os_code } => {
                Self::ChannelUnavailable { channel, os_code }
            }
            DvcOpenError::Io(e) => Self::Io(e),
        }
    }
}

impl From<io::Error> for SessionError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<SessionError> for io::Error {
    fn from(err: SessionError) -> Self {
        match err {
            SessionError::Io(e) => e,
            other @ SessionError::ChannelUnavailable { .. } => {
                io::Error::new(io::ErrorKind::NotConnected, other.to_string())
            }
        }
    }
}

struct ShellEntry {
    control: ConPtyControl,
    command: String,
}

#[derive(Default)]
struct ActiveHandles {
    cancelled: bool,
    canceller: Option<DvcCanceller>,
    shells: HashMap<u32, ShellEntry>,
}

enum RegisterShellError {
    Cancelled,
    AlreadyExists,
    LimitReached,
}

/// Thread-safe control plane shared between the tray UI thread and the DVC worker thread.
pub struct SessionControl {
    shutdown: AtomicBool,
    shutdown_event: OwnedHandle,
    disconnect_event: OwnedHandle,
    wake_event: OwnedHandle,
    active: Mutex<ActiveHandles>,
}

impl SessionControl {
    pub fn new() -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            shutdown: AtomicBool::new(false),
            shutdown_event: create_event(true)?,
            disconnect_event: create_event(true)?,
            wake_event: create_event(false)?,
            active: Mutex::new(ActiveHandles::default()),
        }))
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    /// Wake the worker thread immediately (e.g., on `WTS_REMOTE_CONNECT` or "Retry Now").
    pub fn wake(&self) {
        set_event(&self.wake_event);
    }

    /// Cancel the active DVC and all running shells, letting the worker loop reopen.
    pub fn request_disconnect(&self) {
        let (canceller, controls) = {
            let mut active = match self.active.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            active.cancelled = true;
            set_event(&self.disconnect_event);
            let canceller = active.canceller.clone();
            let controls: Vec<ConPtyControl> = active
                .shells
                .values()
                .map(|s| s.control.clone())
                .collect();
            (canceller, controls)
        };

        if let Some(c) = canceller {
            c.cancel();
        }
        for ctrl in controls {
            ctrl.terminate();
            ctrl.close_pty();
        }
        set_event(&self.wake_event);
    }

    /// Permanently stop the worker thread and tear down all active shells.
    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        set_event(&self.shutdown_event);
        self.request_disconnect();
    }

    /// Sleep until `timeout_ms` elapses, `wake()` is called, or `request_shutdown()` is called.
    pub fn wait_or_wake(&self, timeout_ms: u32) -> WaitOutcome {
        if self.is_shutdown() {
            return WaitOutcome::Shutdown;
        }
        let handles: [HANDLE; 2] = [self.shutdown_event.raw(), self.wake_event.raw()];
        match wait_multiple(&handles, timeout_ms) {
            Ok(Some(0)) => WaitOutcome::Shutdown,
            Ok(Some(1)) => {
                if self.is_shutdown() {
                    WaitOutcome::Shutdown
                } else {
                    WaitOutcome::Woken
                }
            }
            _ => {
                if self.is_shutdown() {
                    WaitOutcome::Shutdown
                } else {
                    WaitOutcome::Timeout
                }
            }
        }
    }

    fn begin_session_attempt(&self) -> bool {
        let mut active = match self.active.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if self.is_shutdown() {
            return false;
        }
        active.cancelled = false;
        active.canceller = None;
        active.shells.clear();
        unsafe {
            ResetEvent(self.disconnect_event.raw());
        }
        true
    }

    fn register_dvc(&self, canceller: DvcCanceller) -> bool {
        let mut active = match self.active.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if active.cancelled || self.is_shutdown() {
            canceller.cancel();
            return false;
        }
        active.canceller = Some(canceller);
        true
    }

    fn check_can_spawn(&self, session_id: u32) -> Result<(), RegisterShellError> {
        let active = match self.active.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if active.cancelled || self.is_shutdown() {
            return Err(RegisterShellError::Cancelled);
        }
        if active.shells.contains_key(&session_id) {
            return Err(RegisterShellError::AlreadyExists);
        }
        if active.shells.len() >= MAX_CONCURRENT_SHELLS {
            return Err(RegisterShellError::LimitReached);
        }
        Ok(())
    }

    fn register_shell(
        &self,
        session_id: u32,
        command: String,
        control: ConPtyControl,
        channel: &str,
    ) -> Result<AgentState, RegisterShellError> {
        let mut active = match self.active.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if active.cancelled || self.is_shutdown() {
            drop(active);
            control.terminate();
            control.close_pty();
            return Err(RegisterShellError::Cancelled);
        }
        if active.shells.contains_key(&session_id) {
            drop(active);
            control.terminate();
            control.close_pty();
            return Err(RegisterShellError::AlreadyExists);
        }
        if active.shells.len() >= MAX_CONCURRENT_SHELLS {
            drop(active);
            control.terminate();
            control.close_pty();
            return Err(RegisterShellError::LimitReached);
        }
        active.shells.insert(session_id, ShellEntry { control, command });
        Ok(snapshot_shell_state(&active.shells, channel))
    }

    fn get_shell(&self, session_id: u32) -> Option<ConPtyControl> {
        let active = match self.active.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        active.shells.get(&session_id).map(|s| s.control.clone())
    }

    fn remove_shell(&self, session_id: u32, channel: &str) -> (AgentState, usize) {
        let mut active = match self.active.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        active.shells.remove(&session_id);
        let remaining = active.shells.len();
        (snapshot_shell_state(&active.shells, channel), remaining)
    }

    fn terminate_all_shells(&self) {
        let controls: Vec<ConPtyControl> = {
            let active = match self.active.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            active
                .shells
                .values()
                .map(|s| s.control.clone())
                .collect()
        };
        for ctrl in controls {
            ctrl.terminate();
            ctrl.close_pty();
        }
    }

    fn clear_active(&self) {
        let mut active = match self.active.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        active.canceller = None;
        active.shells.clear();
    }
}

fn snapshot_shell_state(shells: &HashMap<u32, ShellEntry>, channel: &str) -> AgentState {
    match shells.len() {
        0 => AgentState::Listening {
            channel: channel.to_string(),
        },
        1 => {
            let entry = shells.values().next().unwrap();
            AgentState::Connected {
                active_shells: 1,
                summary: format!("{}, PID {}", entry.command, entry.control.pid()),
            }
        }
        n => AgentState::Connected {
            active_shells: n,
            summary: format!("{n} active shells"),
        },
    }
}

struct ActiveGuard<'a>(&'a SessionControl);
impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.clear_active();
    }
}

struct WatcherTask {
    done: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

fn reap_finished_watchers(watchers: &mut Vec<WatcherTask>) {
    let mut i = 0;
    while i < watchers.len() {
        if watchers[i].done.load(Ordering::Acquire) {
            let task = watchers.swap_remove(i);
            let _ = task.handle.join();
        } else {
            i += 1;
        }
    }
}

/// Open the DVC and serve multiplexed ConPTY sessions until the channel closes
/// (or until all shells exit when `config.exit_when_empty` is `true`).
pub fn run_session(config: &SessionConfig) -> io::Result<u32> {
    let control = SessionControl::new()?;
    let noop: Arc<dyn Fn(AgentState) + Send + Sync> = Arc::new(|_| {});
    Ok(run_session_with_control(config, &control, noop)
        .map_err(io::Error::from)?
        .unwrap_or(0))
}

/// Cancellable multiplexed DVC bridge that serves parallel ConPTY shells over a
/// single open DVC connection, reporting live `AgentState` transitions.
///
/// Returns `Ok(Some(exit_code))` on normal shell exit (the last shell's exit
/// code), or `Ok(None)` if cancelled or closed with no shell having exited.
pub fn run_session_with_control(
    config: &SessionConfig,
    session_ctl: &Arc<SessionControl>,
    on_state: Arc<dyn Fn(AgentState) + Send + Sync>,
) -> Result<Option<u32>, SessionError> {
    if !session_ctl.begin_session_attempt() {
        return Ok(None);
    }
    let _guard = ActiveGuard(session_ctl);

    let (mut dvc_reader, dvc_writer, canceller) = open_dvc(&config.channel_name)?;
    if !session_ctl.register_dvc(canceller.clone()) {
        return Ok(None);
    }

    log::info(&format!(
        "opened DVC {:?} (wait_for_start={}, exit_when_empty={})",
        config.channel_name, config.wait_for_start, config.exit_when_empty
    ));
    on_state(AgentState::Listening {
        channel: config.channel_name.clone(),
    });

    let dvc_disconnected = Arc::new(AtomicBool::new(false));
    let has_exit_code = Arc::new(AtomicBool::new(false));
    let last_exit_code = Arc::new(AtomicU32::new(0));
    let mut watchers: Vec<WatcherTask> = Vec::new();

    let spawn_ctx = SpawnContext {
        config: config.clone(),
        session_ctl: Arc::clone(session_ctl),
        dvc_writer: dvc_writer.clone(),
        canceller: canceller.clone(),
        dvc_disconnected: Arc::clone(&dvc_disconnected),
        has_exit_code: Arc::clone(&has_exit_code),
        last_exit_code: Arc::clone(&last_exit_code),
        on_state: Arc::clone(&on_state),
    };

    // In `--immediate` mode, eagerly launch an initial shell under session_id = 1
    // while still allowing the client to open additional parallel shells via Start.
    if !config.wait_for_start {
        if let Err(e) = start_shell(
            &spawn_ctx,
            &mut watchers,
            DEFAULT_IMMEDIATE_SESSION_ID,
            config.cols,
            config.rows,
            &config.command,
        ) {
            return Err(SessionError::Io(e));
        }
    }

    let mut decoder = FrameDecoder::new();
    let mut fatal_err: Option<SessionError> = None;

    loop {
        match dvc_reader.read_message() {
            Ok(Some(msg)) => {
                decoder.push(&msg);
                loop {
                    match decoder.next_frame() {
                        Ok(Some(frame)) => {
                            handle_incoming_frame(&spawn_ctx, &mut watchers, frame);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            log::error(&format!("protocol error: {e}"));
                            let _ = send_frame(
                                &dvc_writer,
                                &Frame::Error {
                                    session_id: SESSION_ID_CONTROL,
                                    message: e.to_string(),
                                },
                            );
                            fatal_err = Some(SessionError::Io(io::Error::new(
                                io::ErrorKind::InvalidData,
                                e.to_string(),
                            )));
                            break;
                        }
                    }
                }
                if fatal_err.is_some() {
                    break;
                }
            }
            Ok(None) => {
                dvc_disconnected.store(true, Ordering::SeqCst);
                break;
            }
            Err(e) => {
                if !session_ctl.is_shutdown() {
                    log::error(&format!("DVC read failed: {e}"));
                }
                dvc_disconnected.store(true, Ordering::SeqCst);
                break;
            }
        }
    }

    // Tear down any shells still running when the DVC closes or is cancelled.
    dvc_disconnected.store(true, Ordering::SeqCst);
    session_ctl.terminate_all_shells();
    for task in watchers {
        let _ = task.handle.join();
    }

    if let Some(err) = fatal_err {
        return Err(err);
    }

    if has_exit_code.load(Ordering::Acquire) {
        Ok(Some(last_exit_code.load(Ordering::Acquire)))
    } else {
        Ok(None)
    }
}

struct SpawnContext {
    config: SessionConfig,
    session_ctl: Arc<SessionControl>,
    dvc_writer: DvcWriter,
    canceller: DvcCanceller,
    dvc_disconnected: Arc<AtomicBool>,
    has_exit_code: Arc<AtomicBool>,
    last_exit_code: Arc<AtomicU32>,
    on_state: Arc<dyn Fn(AgentState) + Send + Sync>,
}

fn handle_incoming_frame(ctx: &SpawnContext, watchers: &mut Vec<WatcherTask>, frame: Frame) {
    match frame {
        Frame::Start {
            session_id,
            cols,
            rows,
            command,
        } => {
            reap_finished_watchers(watchers);
            let cols = if cols > 0 { cols } else { ctx.config.cols };
            let rows = if rows > 0 { rows } else { ctx.config.rows };
            let cmd = if command.is_empty() {
                ctx.config.command.as_str()
            } else {
                command.as_str()
            };
            if let Err(e) = start_shell(ctx, watchers, session_id, cols, rows, cmd) {
                log::error(&format!("failed to start shell session {session_id}: {e}"));
            }
        }
        Frame::Data { session_id, data } => {
            if let Some(control) = ctx.session_ctl.get_shell(session_id) {
                if let Err(e) = control.write_input(&data) {
                    log::error(&format!(
                        "ConPTY input write failed for session {session_id}: {e}"
                    ));
                }
            }
        }
        Frame::Resize {
            session_id,
            cols,
            rows,
        } => {
            if let Some(control) = ctx.session_ctl.get_shell(session_id) {
                if let Err(e) = control.resize(cols, rows) {
                    log::error(&format!(
                        "resize({cols}x{rows}) failed for session {session_id}: {e}"
                    ));
                }
            }
        }
        Frame::Close { session_id } => {
            if let Some(control) = ctx.session_ctl.get_shell(session_id) {
                log::info(&format!(
                    "closing shell session {session_id} (pid={}) at client request",
                    control.pid()
                ));
                control.terminate();
                control.close_pty();
            }
        }
        Frame::Ping(payload) => {
            let _ = send_frame(&ctx.dvc_writer, &Frame::Pong(payload));
        }
        Frame::Pong(_) | Frame::Exit { .. } | Frame::Error { .. } => {}
    }
}

fn start_shell(
    ctx: &SpawnContext,
    watchers: &mut Vec<WatcherTask>,
    session_id: u32,
    cols: u16,
    rows: u16,
    command: &str,
) -> io::Result<()> {
    match ctx.session_ctl.check_can_spawn(session_id) {
        Ok(()) => {}
        Err(RegisterShellError::Cancelled) => return Ok(()),
        Err(RegisterShellError::AlreadyExists) => {
            let msg = format!("session {session_id} is already running");
            let _ = send_frame(
                &ctx.dvc_writer,
                &Frame::Error {
                    session_id,
                    message: msg.clone(),
                },
            );
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, msg));
        }
        Err(RegisterShellError::LimitReached) => {
            let msg = format!("maximum concurrent shells ({MAX_CONCURRENT_SHELLS}) reached");
            let _ = send_frame(
                &ctx.dvc_writer,
                &Frame::Error {
                    session_id,
                    message: msg.clone(),
                },
            );
            return Err(io::Error::new(io::ErrorKind::Other, msg));
        }
    }

    let (control, mut pty_output) = match spawn_conpty(command, cols, rows) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = send_frame(
                &ctx.dvc_writer,
                &Frame::Error {
                    session_id,
                    message: e.to_string(),
                },
            );
            return Err(e);
        }
    };

    let pid = control.pid();
    let new_state = match ctx.session_ctl.register_shell(
        session_id,
        command.to_string(),
        control.clone(),
        &ctx.config.channel_name,
    ) {
        Ok(st) => st,
        Err(_) => return Ok(()),
    };

    log::info(&format!(
        "spawned session {session_id}: {command:?} (pid={pid}, size={cols}x{rows})"
    ));
    (ctx.on_state)(new_state);

    // Output pump thread: ConPTY stdout -> DVC Frame::Data { session_id, data }
    let out_writer = ctx.dvc_writer.clone();
    let out_control = control.clone();
    let out_canceller = ctx.canceller.clone();
    let out_disconnected = Arc::clone(&ctx.dvc_disconnected);
    let pty_to_dvc = thread::spawn(move || {
        let mut buf = vec![0u8; 4096];
        loop {
            match pty_output.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let frame = Frame::Data {
                        session_id,
                        data: buf[..n].to_vec(),
                    };
                    if let Err(e) = send_frame(&out_writer, &frame) {
                        log::error(&format!(
                            "DVC write failed on session {session_id}: {e}"
                        ));
                        out_disconnected.store(true, Ordering::SeqCst);
                        out_control.terminate();
                        out_control.close_pty();
                        out_canceller.cancel();
                        break;
                    }
                }
                Err(e) => {
                    log::error(&format!("ConPTY read failed on session {session_id}: {e}"));
                    break;
                }
            }
        }
    });

    // Exit watcher thread: waits for child exit, flushes trailing stdout, then
    // sends Frame::Exit and updates tray state.
    let done = Arc::new(AtomicBool::new(false));
    let done_flag = Arc::clone(&done);
    let w_ctl = Arc::clone(&ctx.session_ctl);
    let w_writer = ctx.dvc_writer.clone();
    let w_canceller = ctx.canceller.clone();
    let w_disconnected = Arc::clone(&ctx.dvc_disconnected);
    let w_has_exit = Arc::clone(&ctx.has_exit_code);
    let w_last_exit = Arc::clone(&ctx.last_exit_code);
    let w_on_state = Arc::clone(&ctx.on_state);
    let w_channel = ctx.config.channel_name.clone();
    let w_exit_when_empty = ctx.config.exit_when_empty;

    let handle = thread::spawn(move || {
        let exit_code = match control.wait_exit() {
            Ok(code) => {
                log::info(&format!(
                    "session {session_id} (pid={pid}) exited with code {code}"
                ));
                Some(code)
            }
            Err(e) => {
                log::error(&format!(
                    "wait_exit failed for session {session_id} (pid={pid}): {e}"
                ));
                None
            }
        };

        // Close ConPTY first so `conhost.exe` flushes trailing output and signals EOF
        // to `pty_to_dvc`, ensuring the client receives all output before `Exit`.
        control.close_pty();
        let _ = pty_to_dvc.join();

        if let Some(code) = exit_code {
            w_last_exit.store(code, Ordering::Release);
            w_has_exit.store(true, Ordering::Release);
            if !w_disconnected.load(Ordering::SeqCst) {
                let _ = send_frame(
                    &w_writer,
                    &Frame::Exit {
                        session_id,
                        exit_code: code,
                    },
                );
            }
        }

        let (updated_state, remaining) = w_ctl.remove_shell(session_id, &w_channel);
        if !w_disconnected.load(Ordering::SeqCst) {
            (w_on_state)(updated_state);
        }

        if w_exit_when_empty && remaining == 0 {
            w_canceller.cancel();
        }

        done_flag.store(true, Ordering::Release);
    });

    watchers.push(WatcherTask { done, handle });
    Ok(())
}

fn send_frame(writer: &DvcWriter, frame: &Frame) -> io::Result<()> {
    let bytes = frame.encode();
    writer.write_all(&bytes)
}
