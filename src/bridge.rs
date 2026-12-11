//! Bidirectional bridge connecting an RDP Dynamic Virtual Channel (`dvc`) to a
//! Windows ConPTY session (`conpty`).

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use crate::conpty::spawn_conpty;
use crate::dvc::{open_dvc, DvcReader, DvcWriter};
use crate::protocol::{Frame, FrameDecoder};

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub channel_name: String,
    pub command: String,
    pub cols: u16,
    pub rows: u16,
    pub wait_for_start: bool,
}

/// Open the DVC, spawn ConPTY, and pump terminal I/O until either the child
/// shell exits or the RDP client closes the virtual channel.
pub fn run_session(config: &SessionConfig) -> io::Result<u32> {
    let (mut dvc_reader, dvc_writer, canceller) = open_dvc(&config.channel_name)?;
    eprintln!(
        "[rdpty] opened DVC {:?} (wait_for_start={})",
        config.channel_name, config.wait_for_start
    );

    let mut decoder = FrameDecoder::new();
    let (mut cols, mut rows, mut command) = (config.cols, config.rows, config.command.clone());

    if config.wait_for_start {
        match wait_for_start_frame(&mut dvc_reader, &dvc_writer, &mut decoder)? {
            Some((c, r, cmd)) => {
                if c > 0 {
                    cols = c;
                }
                if r > 0 {
                    rows = r;
                }
                if !cmd.is_empty() {
                    command = cmd;
                }
            }
            None => {
                eprintln!("[rdpty] client closed channel before sending Start");
                return Ok(0);
            }
        }
    }

    let (control, mut pty_output) = match spawn_conpty(&command, cols, rows) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = send_frame(&dvc_writer, &Frame::Error(e.to_string()));
            return Err(e);
        }
    };

    eprintln!(
        "[rdpty] spawned {:?} (pid={}, size={}x{})",
        command,
        control.pid(),
        cols,
        rows
    );

    let client_disconnected = Arc::new(AtomicBool::new(false));

    // Thread 1: ConPTY stdout -> DVC Frame::Data
    let out_writer = dvc_writer.clone();
    let out_control = control.clone();
    let out_disconnected = Arc::clone(&client_disconnected);
    let pty_to_dvc = thread::spawn(move || {
        let mut buf = vec![0u8; 4096];
        loop {
            match pty_output.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let frame = Frame::Data(buf[..n].to_vec());
                    if let Err(e) = send_frame(&out_writer, &frame) {
                        eprintln!("[rdpty] DVC write failed: {e}");
                        out_disconnected.store(true, Ordering::SeqCst);
                        out_control.terminate();
                        out_control.close_pty();
                        break;
                    }
                }
                Err(e) => {
                    eprintln!("[rdpty] ConPTY read failed: {e}");
                    break;
                }
            }
        }
    });

    // Thread 2: DVC Frame::{Data, Resize, Ping} -> ConPTY
    let in_writer = dvc_writer.clone();
    let in_control = control.clone();
    let in_disconnected = Arc::clone(&client_disconnected);
    let dvc_to_pty = thread::spawn(move || {
        // Drain any frames already buffered during wait_for_start.
        if handle_buffered_frames(&mut decoder, &in_control, &in_writer).is_err() {
            in_control.terminate();
            in_control.close_pty();
            return;
        }

        loop {
            match dvc_reader.read_message() {
                Ok(Some(msg)) => {
                    decoder.push(&msg);
                    if let Err(e) = handle_buffered_frames(&mut decoder, &in_control, &in_writer) {
                        eprintln!("[rdpty] protocol/input error: {e}");
                        let _ = send_frame(&in_writer, &Frame::Error(e.to_string()));
                        in_control.terminate();
                        in_control.close_pty();
                        break;
                    }
                }
                Ok(None) => {
                    in_disconnected.store(true, Ordering::SeqCst);
                    in_control.terminate();
                    in_control.close_pty();
                    break;
                }
                Err(e) => {
                    eprintln!("[rdpty] DVC read failed: {e}");
                    in_disconnected.store(true, Ordering::SeqCst);
                    in_control.terminate();
                    in_control.close_pty();
                    break;
                }
            }
        }
    });

    // Wait for child process termination.
    let exit_code = control.wait_exit()?;
    eprintln!("[rdpty] child process exited with code {exit_code}");

    // Close ConPTY first so `conhost.exe` flushes trailing output and signals EOF
    // to `pty_to_dvc`, ensuring the client receives all output before `Exit`.
    control.close_pty();
    let _ = pty_to_dvc.join();

    if !client_disconnected.load(Ordering::SeqCst) {
        let _ = send_frame(&dvc_writer, &Frame::Exit(exit_code));
    }

    // Cancel any pending overlapped `ReadFile` on the DVC and join reader thread.
    canceller.cancel();
    let _ = dvc_to_pty.join();

    Ok(exit_code)
}

fn wait_for_start_frame(
    reader: &mut DvcReader,
    writer: &DvcWriter,
    decoder: &mut FrameDecoder,
) -> io::Result<Option<(u16, u16, String)>> {
    loop {
        match reader.read_message()? {
            Some(msg) => {
                decoder.push(&msg);
                loop {
                    match decoder.next_frame() {
                        Ok(Some(Frame::Start {
                            cols,
                            rows,
                            command,
                        })) => return Ok(Some((cols, rows, command))),
                        Ok(Some(Frame::Ping(p))) => {
                            let _ = send_frame(writer, &Frame::Pong(p));
                        }
                        Ok(Some(_)) => {
                            // Ignore stray frames prior to Start.
                        }
                        Ok(None) => break,
                        Err(e) => {
                            let _ = send_frame(writer, &Frame::Error(e.to_string()));
                            return Err(io::Error::new(io::ErrorKind::InvalidData, e.to_string()));
                        }
                    }
                }
            }
            None => return Ok(None),
        }
    }
}

fn handle_buffered_frames(
    decoder: &mut FrameDecoder,
    control: &crate::conpty::ConPtyControl,
    writer: &DvcWriter,
) -> io::Result<()> {
    loop {
        match decoder.next_frame() {
            Ok(Some(Frame::Data(bytes))) => {
                control.write_input(&bytes)?;
            }
            Ok(Some(Frame::Resize { cols, rows })) => {
                if let Err(e) = control.resize(cols, rows) {
                    eprintln!("[rdpty] resize({cols}x{rows}) failed: {e}");
                }
            }
            Ok(Some(Frame::Ping(payload))) => {
                let _ = send_frame(writer, &Frame::Pong(payload));
            }
            Ok(Some(_)) => {}
            Ok(None) => return Ok(()),
            Err(e) => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, e.to_string()));
            }
        }
    }
}

fn send_frame(writer: &DvcWriter, frame: &Frame) -> io::Result<()> {
    let bytes = frame.encode();
    writer.write_all(&bytes)
}
