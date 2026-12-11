//! `rdpty`: Direct Windows ConPTY terminal over an RDP Dynamic Virtual Channel.
//!
//! The `protocol` module is cross-platform and can be imported directly by a
//! custom open-source RDP client on macOS, Linux, or Windows.

pub mod autostart;
pub mod icon;
pub mod log;
pub mod protocol;

#[cfg(windows)]
pub mod bridge;
#[cfg(windows)]
pub mod conpty;
#[cfg(windows)]
pub mod dvc;
#[cfg(windows)]
pub mod tray;
#[cfg(windows)]
pub mod win32;
