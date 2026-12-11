#![cfg_attr(windows, windows_subsystem = "windows")]

use rdpty::protocol::DEFAULT_CHANNEL_NAME;

const DEFAULT_COMMAND: &str = "powershell.exe";
const DEFAULT_COLS: u16 = 120;
const DEFAULT_ROWS: u16 = 30;
const DEFAULT_TRAY_RETRY_MS: u32 = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunMode {
    Tray,
    Cli,
    Install,
    Uninstall,
    Status,
    Version,
    Help,
}

#[derive(Debug, PartialEq, Eq)]
struct CliArgs {
    mode: RunMode,
    channel: String,
    command: String,
    cols: u16,
    rows: u16,
    wait_for_start: Option<bool>,
    retry_ms: Option<u64>,
    keep_serving: bool,
    no_start: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            mode: RunMode::Tray,
            channel: DEFAULT_CHANNEL_NAME.to_string(),
            command: DEFAULT_COMMAND.to_string(),
            cols: DEFAULT_COLS,
            rows: DEFAULT_ROWS,
            wait_for_start: None,
            retry_ms: None,
            keep_serving: false,
            no_start: false,
        }
    }
}

#[cfg(any(windows, test))]
impl CliArgs {
    fn tray_wait_for_start(&self) -> bool {
        self.wait_for_start.unwrap_or(true)
    }

    fn tray_retry_ms(&self) -> u32 {
        self.retry_ms
            .map(|v| v.clamp(500, u32::MAX as u64) as u32)
            .unwrap_or(DEFAULT_TRAY_RETRY_MS)
    }

    /// Build the subset of non-default CLI arguments to persist into
    /// `HKCU\...\Run` when installing or enabling sign-in autostart.
    fn persisted_tray_args(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.channel != DEFAULT_CHANNEL_NAME {
            out.push("--channel".to_string());
            out.push(self.channel.clone());
        }
        if self.command != DEFAULT_COMMAND {
            out.push("--cmd".to_string());
            out.push(self.command.clone());
        }
        if self.cols != DEFAULT_COLS {
            out.push("--cols".to_string());
            out.push(self.cols.to_string());
        }
        if self.rows != DEFAULT_ROWS {
            out.push("--rows".to_string());
            out.push(self.rows.to_string());
        }
        if !self.tray_wait_for_start() {
            out.push("--immediate".to_string());
        }
        if let Some(ms) = self.retry_ms {
            if ms != DEFAULT_TRAY_RETRY_MS as u64 {
                out.push("--retry-ms".to_string());
                out.push(ms.to_string());
            }
        }
        out
    }
}

fn print_usage() {
    eprintln!(
        "Usage: rdpty [MODE] [OPTIONS]\n\
         \n\
         Bridges a Windows ConPTY shell directly over an RDP Dynamic Virtual Channel (DVC).\n\
         Runs inside an active Windows RDP session with no administrator rights required.\n\
         \n\
         Modes:\n\
         \x20 (default)           Run as a background system tray agent (--wait-for-start, auto-reconnect)\n\
         \x20 --no-tray, --cli    Run in foreground console mode (no tray icon)\n\
         \x20 --install           Copy to %LOCALAPPDATA%\\Programs\\rdpty, enable sign-in autostart, and launch\n\
         \x20 --uninstall         Disable sign-in autostart, stop running agent, and remove installed copy\n\
         \x20 --status            Show running state, install path, autostart entry, and log path\n\
         \n\
         Options:\n\
         \x20 --channel <NAME>    DVC channel name (default: {DEFAULT_CHANNEL_NAME})\n\
         \x20 --cmd <COMMAND>     Default shell command line (default: {DEFAULT_COMMAND})\n\
         \x20 --cols <N>          Initial terminal width (default: {DEFAULT_COLS})\n\
         \x20 --rows <N>          Initial terminal height (default: {DEFAULT_ROWS})\n\
         \x20 --wait-for-start    Wait for a client Start frame before spawning ConPTY (default in tray mode)\n\
         \x20 --immediate         Spawn ConPTY immediately on DVC open (overrides tray default)\n\
         \x20 --retry-ms <MS>     Retry delay in ms when channel isn't ready (tray default: {DEFAULT_TRAY_RETRY_MS})\n\
         \x20 --loop              Re-open the channel after a session ends (for --no-tray mode)\n\
         \x20 --no-start          With --install, register autostart without launching immediately\n\
         \x20 -V, --version       Show version information\n\
         \x20 -h, --help          Show this help message"
    );
}

fn parse_args<I: IntoIterator<Item = String>>(iter: I) -> Result<CliArgs, String> {
    let mut cfg = CliArgs::default();
    let mut args = iter.into_iter();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                cfg.mode = RunMode::Help;
                return Ok(cfg);
            }
            "-V" | "--version" => {
                cfg.mode = RunMode::Version;
                return Ok(cfg);
            }
            "--tray" => {
                cfg.mode = RunMode::Tray;
            }
            "--no-tray" | "--cli" => {
                cfg.mode = RunMode::Cli;
            }
            "--install" => {
                cfg.mode = RunMode::Install;
            }
            "--uninstall" => {
                cfg.mode = RunMode::Uninstall;
            }
            "--status" => {
                cfg.mode = RunMode::Status;
            }
            "--no-start" => {
                cfg.no_start = true;
            }
            "--channel" => {
                cfg.channel = args
                    .next()
                    .ok_or_else(|| "--channel requires a value".to_string())?;
            }
            "--cmd" => {
                cfg.command = args
                    .next()
                    .ok_or_else(|| "--cmd requires a value".to_string())?;
            }
            "--cols" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--cols requires a value".to_string())?;
                cfg.cols = v
                    .parse()
                    .map_err(|_| format!("invalid --cols value: {v}"))?;
            }
            "--rows" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--rows requires a value".to_string())?;
                cfg.rows = v
                    .parse()
                    .map_err(|_| format!("invalid --rows value: {v}"))?;
            }
            "--wait-for-start" => {
                cfg.wait_for_start = Some(true);
            }
            "--immediate" => {
                cfg.wait_for_start = Some(false);
            }
            "--retry-ms" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--retry-ms requires a value".to_string())?;
                cfg.retry_ms = Some(
                    v.parse()
                        .map_err(|_| format!("invalid --retry-ms value: {v}"))?,
                );
            }
            "--loop" => {
                cfg.keep_serving = true;
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
    }

    Ok(cfg)
}

#[cfg(windows)]
fn main() {
    use std::thread;
    use std::time::Duration;

    use rdpty::autostart;
    use rdpty::bridge::{run_session, SessionConfig};
    use rdpty::log;
    use rdpty::tray::{run_tray, TrayConfig};
    use rdpty::win32::attach_parent_console_if_needed;

    let cli = match parse_args(std::env::args().skip(1)) {
        Ok(c) => c,
        Err(msg) => {
            attach_parent_console_if_needed();
            eprintln!("error: {msg}");
            print_usage();
            std::process::exit(2);
        }
    };

    match cli.mode {
        RunMode::Help => {
            attach_parent_console_if_needed();
            print_usage();
            return;
        }
        RunMode::Version => {
            attach_parent_console_if_needed();
            println!("rdpty {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        RunMode::Install => {
            attach_parent_console_if_needed();
            let extra_args = cli.persisted_tray_args();
            match autostart::install_self(&extra_args, !cli.no_start) {
                Ok(report) => {
                    if report.stopped_previous {
                        println!("Stopped previous running rdpty agent.");
                    }
                    if report.copied_binary {
                        println!("Installed binary: {}", report.installed_path.display());
                    } else {
                        println!("Using binary at:  {}", report.installed_path.display());
                    }
                    println!("Sign-in autostart: {}", report.run_command);
                    if report.started {
                        println!("Started rdpty tray agent.");
                    }
                }
                Err(e) => {
                    eprintln!("install failed: {e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        RunMode::Uninstall => {
            attach_parent_console_if_needed();
            match autostart::uninstall_self() {
                Ok(report) => {
                    if report.stopped_running {
                        println!("Stopped running rdpty agent.");
                    }
                    if report.removed_autostart {
                        println!("Removed sign-in autostart entry.");
                    } else {
                        println!("Sign-in autostart was not enabled.");
                    }
                    if report.removed_binary {
                        println!("Removed binary: {}", report.installed_path.display());
                    } else if report.self_binary_remains {
                        println!(
                            "Autostart removed. Delete this executable manually to finish cleanup: {}",
                            report.installed_path.display()
                        );
                    }
                }
                Err(e) => {
                    eprintln!("uninstall failed: {e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        RunMode::Status => {
            attach_parent_console_if_needed();
            match autostart::status_report() {
                Ok(st) => {
                    println!(
                        "Tray agent running: {}",
                        if st.running { "yes" } else { "no" }
                    );
                    println!(
                        "Installed binary:   {} ({})",
                        st.installed_path.display(),
                        if st.binary_installed {
                            "present"
                        } else {
                            "not installed"
                        }
                    );
                    match st.autostart_command {
                        Some(cmd) => println!("Sign-in autostart:  enabled ({cmd})"),
                        None => println!("Sign-in autostart:  disabled"),
                    }
                    println!("Log file:           {}", st.log_path.display());
                }
                Err(e) => {
                    eprintln!("status failed: {e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        RunMode::Tray => {
            log::set_stderr_enabled(false);
            let tray_cfg = TrayConfig {
                session: SessionConfig {
                    channel_name: cli.channel.clone(),
                    command: cli.command.clone(),
                    cols: cli.cols,
                    rows: cli.rows,
                    wait_for_start: cli.tray_wait_for_start(),
                    exit_when_empty: false,
                },
                retry_ms: cli.tray_retry_ms(),
                autostart_args: cli.persisted_tray_args(),
            };
            if let Err(e) = run_tray(tray_cfg) {
                log::error(&format!("tray agent exited with error: {e}"));
                std::process::exit(1);
            }
            return;
        }
        RunMode::Cli => {
            attach_parent_console_if_needed();
            log::set_stderr_enabled(true);
        }
    }

    let retry_ms = cli.retry_ms.unwrap_or(0);
    let wait_for_start = cli.wait_for_start.unwrap_or(false);
    let config = SessionConfig {
        channel_name: cli.channel,
        command: cli.command,
        cols: cli.cols,
        rows: cli.rows,
        wait_for_start,
        exit_when_empty: !wait_for_start && !cli.keep_serving,
    };

    loop {
        match run_session(&config) {
            Ok(code) => {
                if !cli.keep_serving {
                    std::process::exit(code as i32);
                }
            }
            Err(e) => {
                log::error(&format!("session error: {e}"));
                if retry_ms == 0 && !cli.keep_serving {
                    std::process::exit(1);
                }
            }
        }

        let delay = if retry_ms > 0 { retry_ms } else { 1000 };
        thread::sleep(Duration::from_millis(delay));
    }
}

#[cfg(not(windows))]
fn main() {
    match parse_args(std::env::args().skip(1)) {
        Ok(cfg) if cfg.mode == RunMode::Help => {
            print_usage();
            return;
        }
        Ok(cfg) if cfg.mode == RunMode::Version => {
            println!("rdpty {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Ok(_) => {}
        Err(msg) => {
            eprintln!("error: {msg}");
            print_usage();
            std::process::exit(2);
        }
    }

    eprintln!(
        "rdpty server binary must be compiled and run on Windows (inside an RDP session).\n\
         Cross-compile from macOS/Linux with:\n\
         \x20 cargo build --release --target x86_64-pc-windows-gnu\n\
         Or import `rdpty::protocol` in your client crate."
    );
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<CliArgs, String> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn default_mode_is_tray_with_wait_for_start() {
        let cfg = parse(&[]).unwrap();
        assert_eq!(cfg.mode, RunMode::Tray);
        assert!(cfg.tray_wait_for_start());
        assert_eq!(cfg.tray_retry_ms(), DEFAULT_TRAY_RETRY_MS);
        assert!(cfg.persisted_tray_args().is_empty());
    }

    #[test]
    fn install_preserves_custom_tray_flags() {
        let cfg = parse(&[
            "--install",
            "--channel",
            "custom::v2",
            "--cmd",
            "pwsh.exe",
            "--immediate",
            "--no-start",
        ])
        .unwrap();
        assert_eq!(cfg.mode, RunMode::Install);
        assert!(cfg.no_start);
        assert_eq!(
            cfg.persisted_tray_args(),
            vec![
                "--channel",
                "custom::v2",
                "--cmd",
                "pwsh.exe",
                "--immediate"
            ]
        );
    }

    #[test]
    fn cli_mode_parses_loop_and_retry() {
        let cfg = parse(&[
            "--no-tray",
            "--wait-for-start",
            "--loop",
            "--retry-ms",
            "750",
        ])
        .unwrap();
        assert_eq!(cfg.mode, RunMode::Cli);
        assert_eq!(cfg.wait_for_start, Some(true));
        assert!(cfg.keep_serving);
        assert_eq!(cfg.retry_ms, Some(750));
    }

    #[test]
    fn version_flags_select_version_mode() {
        assert_eq!(parse(&["-V"]).unwrap().mode, RunMode::Version);
        assert_eq!(parse(&["--version"]).unwrap().mode, RunMode::Version);
    }
}
