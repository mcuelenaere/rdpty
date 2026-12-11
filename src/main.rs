use rdpty::protocol::DEFAULT_CHANNEL_NAME;

#[derive(Debug)]
struct CliArgs {
    channel: String,
    command: String,
    cols: u16,
    rows: u16,
    wait_for_start: bool,
    retry_ms: u64,
    keep_serving: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            channel: DEFAULT_CHANNEL_NAME.to_string(),
            command: "powershell.exe".to_string(),
            cols: 120,
            rows: 30,
            wait_for_start: false,
            retry_ms: 0,
            keep_serving: false,
        }
    }
}

fn print_usage() {
    eprintln!(
        "Usage: rdpty [OPTIONS]\n\
         \n\
         Bridges a Windows ConPTY shell directly over an RDP Dynamic Virtual Channel (DVC).\n\
         Run inside an active Windows RDP session (no administrator rights required).\n\
         \n\
         Options:\n\
         \x20 --channel <NAME>    DVC channel name (default: {DEFAULT_CHANNEL_NAME})\n\
         \x20 --cmd <COMMAND>     Shell command line (default: powershell.exe)\n\
         \x20 --cols <N>          Initial terminal width (default: 120)\n\
         \x20 --rows <N>          Initial terminal height (default: 30)\n\
         \x20 --wait-for-start    Wait for a client Start frame before spawning ConPTY\n\
         \x20 --retry-ms <MS>     Retry opening the DVC every MS ms if client isn't ready\n\
         \x20 --loop              Re-open the channel after a session ends\n\
         \x20 -h, --help          Show this help message"
    );
}

fn parse_args() -> Result<CliArgs, String> {
    let mut cfg = CliArgs::default();
    let mut args = std::env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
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
                cfg.wait_for_start = true;
            }
            "--retry-ms" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--retry-ms requires a value".to_string())?;
                cfg.retry_ms = v
                    .parse()
                    .map_err(|_| format!("invalid --retry-ms value: {v}"))?;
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

    use rdpty::bridge::{run_session, SessionConfig};

    let cli = match parse_args() {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("error: {msg}");
            print_usage();
            std::process::exit(2);
        }
    };

    let config = SessionConfig {
        channel_name: cli.channel,
        command: cli.command,
        cols: cli.cols,
        rows: cli.rows,
        wait_for_start: cli.wait_for_start,
    };

    loop {
        match run_session(&config) {
            Ok(code) => {
                if !cli.keep_serving {
                    std::process::exit(code as i32);
                }
            }
            Err(e) => {
                eprintln!("[rdpty] session error: {e}");
                if cli.retry_ms == 0 && !cli.keep_serving {
                    std::process::exit(1);
                }
            }
        }

        let delay = if cli.retry_ms > 0 {
            cli.retry_ms
        } else {
            1000
        };
        thread::sleep(Duration::from_millis(delay));
    }
}

#[cfg(not(windows))]
fn main() {
    let _ = parse_args();
    eprintln!(
        "rdpty server binary must be compiled and run on Windows (inside an RDP session).\n\
         Cross-compile from macOS/Linux with:\n\
         \x20 cargo build --release --target x86_64-pc-windows-gnu\n\
         Or import `rdpty::protocol` in your client crate."
    );
    std::process::exit(1);
}
