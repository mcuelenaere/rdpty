//! Non-administrator per-user autostart and portable self-install helpers.
//!
//! Uses `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` and
//! `%LOCALAPPDATA%\Programs\rdpty\rdpty.exe` — zero administrator privileges
//! or UAC prompts required.

use std::path::Path;

/// Hidden Win32 window class name shared with `tray.rs` so `--install`,
/// `--uninstall`, and `--status` can locate or cleanly stop a running agent.
pub const TRAY_WINDOW_CLASS: &str = "rdpty::TrayWindow";

/// Registry subkey under `HKEY_CURRENT_USER` for per-user sign-in autostart.
pub const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Value name stored under `HKCU\...\Run`.
pub const RUN_VALUE_NAME: &str = "rdpty";

/// Build a Windows command line suitable for `HKCU\...\Run`, quoting the
/// executable path and any arguments that contain whitespace or quotes.
pub fn format_run_command(exe_path: &Path, args: &[String]) -> String {
    let mut cmd = quote_win_arg(&exe_path.to_string_lossy(), true);
    for arg in args {
        cmd.push(' ');
        cmd.push_str(&quote_win_arg(arg, false));
    }
    cmd
}

fn quote_win_arg(arg: &str, always_quote: bool) -> String {
    let needs_quotes = always_quote
        || arg.is_empty()
        || arg.chars().any(|c| c == ' ' || c == '\t' || c == '"');
    if !needs_quotes {
        return arg.to_string();
    }

    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(windows)]
mod imp {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::ptr;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{format_run_command, RUN_SUBKEY, RUN_VALUE_NAME, TRAY_WINDOW_CLASS};
    use crate::log;
    use crate::win32::{
        to_wide_null, FindWindowW, PostMessageW, RegCloseKey, RegCreateKeyExW, RegDeleteValueW,
        RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, DWORD, ERROR_FILE_NOT_FOUND,
        ERROR_SUCCESS, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, WM_CLOSE,
    };

    #[derive(Debug)]
    pub struct InstallReport {
        pub installed_path: PathBuf,
        pub copied_binary: bool,
        pub stopped_previous: bool,
        pub run_command: String,
        pub started: bool,
    }

    #[derive(Debug)]
    pub struct UninstallReport {
        pub stopped_running: bool,
        pub removed_autostart: bool,
        pub removed_binary: bool,
        pub installed_path: PathBuf,
        pub self_binary_remains: bool,
    }

    #[derive(Debug)]
    pub struct StatusReport {
        pub running: bool,
        pub installed_path: PathBuf,
        pub binary_installed: bool,
        pub autostart_command: Option<String>,
        pub log_path: PathBuf,
    }

    /// Standard non-admin per-user install location:
    /// `%LOCALAPPDATA%\Programs\rdpty\rdpty.exe`.
    pub fn default_install_path() -> io::Result<PathBuf> {
        let local = std::env::var_os("LOCALAPPDATA").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "LOCALAPPDATA environment variable is not set",
            )
        })?;
        Ok(PathBuf::from(local)
            .join("Programs")
            .join("rdpty")
            .join("rdpty.exe"))
    }

    /// Read the current `HKCU\...\Run\rdpty` value if present.
    pub fn query_autostart() -> io::Result<Option<String>> {
        let subkey = to_wide_null(RUN_SUBKEY);
        let value_name = to_wide_null(RUN_VALUE_NAME);
        let mut hkey: HKEY = ptr::null_mut();

        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            )
        };
        if status as u32 == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status as u32 != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status));
        }

        let res = (|| -> io::Result<Option<String>> {
            let mut value_type: DWORD = 0;
            let mut byte_len: DWORD = 0;
            let probe = unsafe {
                RegQueryValueExW(
                    hkey,
                    value_name.as_ptr(),
                    ptr::null_mut(),
                    &mut value_type,
                    ptr::null_mut(),
                    &mut byte_len,
                )
            };
            if probe as u32 == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if probe as u32 != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(probe));
            }
            if byte_len == 0 {
                return Ok(Some(String::new()));
            }

            let word_len = (byte_len as usize + 1) / 2;
            let mut buf = vec![0u16; word_len];
            let mut read_bytes = (word_len * 2) as DWORD;
            let read = unsafe {
                RegQueryValueExW(
                    hkey,
                    value_name.as_ptr(),
                    ptr::null_mut(),
                    &mut value_type,
                    buf.as_mut_ptr() as *mut u8,
                    &mut read_bytes,
                )
            };
            if read as u32 != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(read));
            }

            let actual_words = (read_bytes as usize / 2).min(buf.len());
            let slice = &buf[..actual_words];
            let trimmed = match slice.iter().position(|&c| c == 0) {
                Some(pos) => &slice[..pos],
                None => slice,
            };
            Ok(Some(String::from_utf16_lossy(trimmed)))
        })();

        unsafe {
            RegCloseKey(hkey);
        }
        res
    }

    pub fn is_enabled() -> bool {
        matches!(query_autostart(), Ok(Some(v)) if !v.trim().is_empty())
    }

    /// Enable sign-in autostart in `HKCU\...\Run` for `exe_path` and `args`.
    pub fn enable(exe_path: &Path, args: &[String]) -> io::Result<String> {
        let cmd = format_run_command(exe_path, args);
        let subkey = to_wide_null(RUN_SUBKEY);
        let value_name = to_wide_null(RUN_VALUE_NAME);
        let data_wide = to_wide_null(&cmd);

        let mut hkey: HKEY = ptr::null_mut();
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                ptr::null_mut(),
                0,
                KEY_SET_VALUE,
                ptr::null(),
                &mut hkey,
                ptr::null_mut(),
            )
        };
        if status as u32 != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status));
        }

        let set_status = unsafe {
            RegSetValueExW(
                hkey,
                value_name.as_ptr(),
                0,
                REG_SZ,
                data_wide.as_ptr() as *const u8,
                (data_wide.len() * 2) as DWORD,
            )
        };
        unsafe {
            RegCloseKey(hkey);
        }

        if set_status as u32 != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(set_status));
        }
        Ok(cmd)
    }

    /// Disable sign-in autostart by removing `HKCU\...\Run\rdpty`.
    /// Returns `Ok(true)` if an entry existed and was removed.
    pub fn disable() -> io::Result<bool> {
        let subkey = to_wide_null(RUN_SUBKEY);
        let value_name = to_wide_null(RUN_VALUE_NAME);
        let mut hkey: HKEY = ptr::null_mut();

        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if status as u32 == ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        if status as u32 != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status));
        }

        let del = unsafe { RegDeleteValueW(hkey, value_name.as_ptr()) };
        unsafe {
            RegCloseKey(hkey);
        }

        if del as u32 == ERROR_FILE_NOT_FOUND {
            Ok(false)
        } else if del as u32 != ERROR_SUCCESS {
            Err(io::Error::from_raw_os_error(del))
        } else {
            Ok(true)
        }
    }

    /// Returns `true` if a tray agent window is currently open in this session.
    pub fn is_tray_running() -> bool {
        let cls = to_wide_null(TRAY_WINDOW_CLASS);
        let hwnd = unsafe { FindWindowW(cls.as_ptr(), ptr::null()) };
        !hwnd.is_null()
    }

    /// Ask any running `rdpty` tray agent in this session to shut down cleanly,
    /// waiting up to `timeout` for it to exit.
    pub fn stop_running_tray(timeout: Duration) -> bool {
        let cls = to_wide_null(TRAY_WINDOW_CLASS);
        let hwnd = unsafe { FindWindowW(cls.as_ptr(), ptr::null()) };
        if hwnd.is_null() {
            return false;
        }
        unsafe {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
            let still = unsafe { FindWindowW(cls.as_ptr(), ptr::null()) };
            if still.is_null() {
                // Give the process a brief moment to release its executable file lock.
                thread::sleep(Duration::from_millis(100));
                return true;
            }
        }
        true
    }

    /// Copy the current executable into `%LOCALAPPDATA%\Programs\rdpty\rdpty.exe`,
    /// register `HKCU\...\Run`, and optionally launch the installed tray agent.
    pub fn install_self(extra_args: &[String], start_after: bool) -> io::Result<InstallReport> {
        let current = std::env::current_exe()?;
        let target = default_install_path()?;

        let stopped_previous = stop_running_tray(Duration::from_secs(4));

        let same_location = paths_equal(&current, &target);
        let copied_binary = if same_location {
            false
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            copy_with_retry(&current, &target)?;
            true
        };

        let run_command = enable(&target, extra_args)?;

        let started = if start_after {
            Command::new(&target).args(extra_args).spawn()?;
            true
        } else {
            false
        };

        Ok(InstallReport {
            installed_path: target,
            copied_binary,
            stopped_previous,
            run_command,
            started,
        })
    }

    /// Remove `HKCU\...\Run`, stop any running tray agent, and remove the
    /// installed copy in `%LOCALAPPDATA%\Programs\rdpty\rdpty.exe` when possible.
    pub fn uninstall_self() -> io::Result<UninstallReport> {
        let current = std::env::current_exe()?;
        let target = default_install_path()?;

        let removed_autostart = disable()?;
        let stopped_running = stop_running_tray(Duration::from_secs(4));

        let mut removed_binary = false;
        let mut self_binary_remains = false;

        if target.exists() {
            if paths_equal(&current, &target) {
                self_binary_remains = true;
            } else {
                remove_with_retry(&target)?;
                removed_binary = true;
                if let Some(parent) = target.parent() {
                    let _ = fs::remove_dir(parent);
                }
            }
        }

        Ok(UninstallReport {
            stopped_running,
            removed_autostart,
            removed_binary,
            installed_path: target,
            self_binary_remains,
        })
    }

    pub fn status_report() -> io::Result<StatusReport> {
        let installed_path = default_install_path()?;
        Ok(StatusReport {
            running: is_tray_running(),
            binary_installed: installed_path.exists(),
            installed_path,
            autostart_command: query_autostart()?,
            log_path: log::log_file_path(),
        })
    }

    fn paths_equal(a: &Path, b: &Path) -> bool {
        let ca = fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
        let cb = fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
        ca.to_string_lossy()
            .eq_ignore_ascii_case(&cb.to_string_lossy())
    }

    fn copy_with_retry(src: &Path, dst: &Path) -> io::Result<()> {
        let mut last_err = None;
        for _ in 0..10 {
            match fs::copy(src, dst) {
                Ok(_) => return Ok(()),
                Err(e) => {
                    last_err = Some(e);
                    thread::sleep(Duration::from_millis(150));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::Other, "copy failed")))
    }

    fn remove_with_retry(path: &Path) -> io::Result<()> {
        let mut last_err = None;
        for _ in 0..10 {
            match fs::remove_file(path) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_err = Some(e);
                    thread::sleep(Duration::from_millis(150));
                }
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::Other, "remove failed")))
    }
}

#[cfg(windows)]
pub use imp::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_run_command_with_proper_windows_quoting() {
        let exe = Path::new(r"C:\Users\Jane Doe\AppData\Local\Programs\rdpty\rdpty.exe");
        assert_eq!(
            format_run_command(exe, &[]),
            r#""C:\Users\Jane Doe\AppData\Local\Programs\rdpty\rdpty.exe""#
        );

        let args = vec![
            "--channel".to_string(),
            "rdpty::v1".to_string(),
            "--cmd".to_string(),
            r#"pwsh.exe -NoLogo -Command "echo hi""#.to_string(),
        ];
        assert_eq!(
            format_run_command(exe, &args),
            r#""C:\Users\Jane Doe\AppData\Local\Programs\rdpty\rdpty.exe" --channel rdpty::v1 --cmd "pwsh.exe -NoLogo -Command \"echo hi\"""#
        );
    }
}
