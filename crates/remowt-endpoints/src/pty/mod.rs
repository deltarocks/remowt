pub use remowt_link_shared::generated::remowt::pty::service::Client as PtyClient;
pub use remowt_link_shared::generated::remowt::pty::service::Error;
pub use remowt_link_shared::generated::remowt::pty::{Foreground, Shell, ShellSpec};

#[cfg(any(windows, test))]
mod command_line;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod guard;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(any(target_os = "linux", target_os = "android", windows))]
mod server;
#[cfg(windows)]
mod windows;

#[cfg(any(target_os = "linux", target_os = "android"))]
pub use guard::guard;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use linux::{AsyncPty, Process, Resizer, Shell as OwnShell, spawn};
#[cfg(any(target_os = "linux", target_os = "android", windows))]
pub use server::Pty;

pub const GUARD: &str = "pty-guard";
